//go:build ignore

// Drives internal/filetransfer and prints deterministic outputs, one check per
// line with tabs between fields. With -verify <dir>, reads wire frames written
// by noxa-filetransfer and decodes them with Go's netproto.ReadFrame + JSON.
//
// Run from the repository root:
//
//	go run rust/golden/filetransfer/gen.go
package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"math"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"time"

	"noxa/internal/filetransfer"
	"noxa/internal/netproto"
	"noxa/internal/store"
)

type memStore struct {
	files map[string]store.FileRecord
}

func newMemStore() *memStore { return &memStore{files: map[string]store.FileRecord{}} }
func key(ch int64, folder, name string) string {
	return fmt.Sprintf("%d/%s/%s", ch, folder, name)
}
func (m *memStore) AddFile(_ context.Context, rec store.FileRecord) error {
	m.files[key(rec.ChannelID, rec.Folder, rec.Name)] = rec
	return nil
}
func (m *memStore) GetFile(_ context.Context, ch int64, folder, name string) (*store.FileRecord, error) {
	rec, ok := m.files[key(ch, folder, name)]
	if !ok {
		return nil, store.ErrFileNotFound
	}
	cp := rec
	return &cp, nil
}
func (m *memStore) ListFiles(_ context.Context, ch int64, folder string) ([]store.FileRecord, error) {
	var out []store.FileRecord
	for _, r := range m.files {
		if r.ChannelID == ch && r.Folder == folder {
			out = append(out, r)
		}
	}
	return out, nil
}
func (m *memStore) ListFileFolders(_ context.Context, _ int64) ([]string, error) { return nil, nil }
func (m *memStore) ListFileVersions(_ context.Context, _ int64, _, _ string) ([]store.FileRecord, error) {
	return nil, nil
}
func (m *memStore) RenameFile(ctx context.Context, ch int64, f, n, nf, nn string) error {
	return m.MoveFile(ctx, ch, f, n, ch, nf, nn)
}
func (m *memStore) MoveFile(_ context.Context, ch int64, f, n string, nch int64, nf, nn string) error {
	k := key(ch, f, n)
	rec, ok := m.files[k]
	if !ok {
		return store.ErrFileNotFound
	}
	nk := key(nch, nf, nn)
	if _, exists := m.files[nk]; exists {
		return store.ErrFileExists
	}
	delete(m.files, k)
	rec.ChannelID, rec.Folder, rec.Name = nch, nf, nn
	m.files[nk] = rec
	return nil
}
func (m *memStore) DeleteFile(_ context.Context, ch int64, f, n string) error {
	delete(m.files, key(ch, f, n))
	return nil
}
func (m *memStore) FindFileBySHA(_ context.Context, _ int64, _, _, _ string) (*store.FileRecord, error) {
	return nil, nil
}
func (m *memStore) ChannelFileUsage(_ context.Context, ch int64) (int64, error) {
	var total int64
	for _, r := range m.files {
		if r.ChannelID == ch {
			total += r.Size
		}
	}
	return total, nil
}
func (m *memStore) UploaderFileUsage(_ context.Context, uploader string) (int64, error) {
	var total int64
	for _, r := range m.files {
		if r.Uploader == uploader {
			total += r.Size
		}
	}
	return total, nil
}
func (m *memStore) FileContentUsage(_ context.Context, _ int64, _, _ string) (int64, int64, error) {
	return 0, 0, nil
}
func (m *memStore) UploaderContentUsageExcept(_ context.Context, _ int64, _, _, _, _ string) (int64, error) {
	return 0, nil
}

func verifyDir(dir string) {
	raw, err := os.ReadFile(filepath.Join(dir, "wire.bin"))
	if err != nil {
		panic(err)
	}
	r := bytes.NewReader(raw)
	// Frame 1: InitMsg
	f1, err := netproto.ReadFrameLimit(r, 4096)
	if err != nil || f1.Type != 1 {
		panic(fmt.Sprintf("frame 1: %+v %v", f1, err))
	}
	var init struct {
		Token      string `json:"token"`
		TransferID string `json:"transfer_id"`
		Offset     int64  `json:"offset"`
	}
	if err := json.Unmarshal(f1.Payload, &init); err != nil {
		panic(err)
	}
	if init.Token != "tok-abc" || init.TransferID != "id-123" || init.Offset != 4096 {
		panic(fmt.Sprintf("unexpected init: %+v", init))
	}
	// Frame 2: Chunk
	f2, err := netproto.ReadFrame(r)
	if err != nil || f2.Type != 2 || string(f2.Payload) != "hello-wire-bytes" {
		panic(fmt.Sprintf("frame 2: %+v %v", f2, err))
	}
	// Frame 3: DigestMsg
	f3, err := netproto.ReadFrame(r)
	if err != nil || f3.Type != 3 {
		panic(fmt.Sprintf("frame 3: %+v %v", f3, err))
	}
	var dig struct {
		SHA256 string `json:"sha256"`
	}
	if err := json.Unmarshal(f3.Payload, &dig); err != nil {
		panic(err)
	}
	sum := sha256.Sum256([]byte("hello-wire-bytes"))
	if dig.SHA256 != hex.EncodeToString(sum[:]) {
		panic(fmt.Sprintf("digest mismatch: %s", dig.SHA256))
	}
	// Frame 4: StatusMsg
	f4, err := netproto.ReadFrame(r)
	if err != nil || f4.Type != 4 {
		panic(fmt.Sprintf("frame 4: %+v %v", f4, err))
	}
	var st struct {
		OK    bool   `json:"ok"`
		Error string `json:"error"`
	}
	if err := json.Unmarshal(f4.Payload, &st); err != nil {
		panic(err)
	}
	if !st.OK || st.Error != "" {
		panic(fmt.Sprintf("unexpected status: %+v", st))
	}
}

func main() {
	verify := flag.String("verify", "", "verify wire frames written by Rust")
	flag.Parse()
	if *verify != "" {
		verifyDir(*verify)
		return
	}

	// Constants & sentinel errors
	fmt.Printf("const\tLinkTTLSecs\t%d\n", int64(filetransfer.LinkTTL/time.Second))
	fmt.Printf("const\tDefaultOrphanGraceSecs\t%d\n", int64(filetransfer.DefaultOrphanGrace/time.Second))
	fmt.Printf("const\tMinOrphanGraceSecs\t%d\n", int64(filetransfer.MinOrphanGrace/time.Second))
	for _, pair := range []struct {
		name string
		err  error
	}{
		{"ErrAccessRevoked", filetransfer.ErrAccessRevoked},
		{"ErrTooManyPendingTransfers", filetransfer.ErrTooManyPendingTransfers},
		{"ErrTooManyActiveTransfers", filetransfer.ErrTooManyActiveTransfers},
		{"ErrQuotaExceeded", filetransfer.ErrQuotaExceeded},
		{"ErrUploaderQuotaExceeded", filetransfer.ErrUploaderQuotaExceeded},
		{"ErrTooLarge", filetransfer.ErrTooLarge},
		{"ErrInvalidName", filetransfer.ErrInvalidName},
		{"ErrChannelDeleted", filetransfer.ErrChannelDeleted},
		{"ErrEncryptedAttachment", filetransfer.ErrEncryptedAttachment},
		{"ErrTooManyLinks", filetransfer.ErrTooManyLinks},
		{"ErrUploadInProgress", filetransfer.ErrUploadInProgress},
		{"ErrNameAliasesExistingFile", filetransfer.ErrNameAliasesExistingFile},
		{"ErrConnectionRejected", filetransfer.ErrConnectionRejected},
	} {
		fmt.Printf("sentinel\t%s\t%s\n", pair.name, pair.err.Error())
	}

	// Quota math including int64 overflow boundary
	for _, tc := range []struct {
		label      string
		used, lim  int64
		size       int64
	}{
		{"unlimited", 1000, 0, math.MaxInt64},
		{"exact_fit", 512, 1024, 512},
		{"one_over", 512, 1024, 513},
		{"already_over", 2048, 1024, 0},
		{"overflow_safe", 1, 1 << 20, math.MaxInt64},
	} {
		q := filetransfer.Quota{Used: tc.used, Limit: tc.lim}
		fmt.Printf("quota\t%s\t%v\n", tc.label, q.Exceeded(tc.size))
	}

	// Name & folder validation via InitUpload
	tmpDir, err := os.MkdirTemp("", "noxa-ft-golden-*")
	if err != nil {
		panic(err)
	}
	defer os.RemoveAll(tmpDir)

	st := newMemStore()
	srv := filetransfer.New(filetransfer.Config{
		Addr:           "127.0.0.1:12336",
		RootDir:        tmpDir,
		MaxSizeMB:      2,
		ChannelQuotaMB: 1,
		UserQuotaMB:    1,
	}, st, nil)
	fmt.Printf("server\tport\t%d\n", srv.Port())
	fmt.Printf("server\tfingerprint_plain\t%q\n", srv.Fingerprint())

	ctx := context.Background()
	for _, name := range []string{
		"report.pdf",
		"notes.part-review.txt",
		"spec.v4",
		"spec.v1",
		"spec.v3",
		"a.txt.part-r" + strings.Repeat("ab", 16),
		"a.txt.part-" + strings.Repeat("cd", 8),
		"CON",
		"nul.txt",
		"COM1",
		"LPT\u00b2.doc",
		"bad.",
		"bad ",
		"../escape",
		"a/b",
		`a\b`,
		strings.Repeat("a", 216),
		strings.Repeat("a", 217),
	} {
		_, _, err := srv.InitUpload(ctx, 7, "", name, 10, "u1", 0)
		label := name
		if len(label) > 40 {
			label = fmt.Sprintf("len_%d", len(name))
		}
		fmt.Printf("name\t%s\tinvalid=%v\tok=%v\n", label, errors.Is(err, filetransfer.ErrInvalidName), err == nil)
	}

	for _, folder := range []string{
		"",
		"docs",
		"docs/2026",
		"..",
		"../etc",
		"a//b",
		"/abs",
		"a/",
		`a\b`,
		"docs/CON",
	} {
		_, _, err := srv.InitUpload(ctx, 7, folder, "ok.txt", 10, "u1", 0)
		fmt.Printf("folder\t%q\tinvalid=%v\tok=%v\n", folder, errors.Is(err, filetransfer.ErrInvalidName), err == nil)
	}

	// Size and quota checks at InitUpload
	_, _, err = srv.InitUpload(ctx, 7, "", "zero.txt", 0, "u1", 0)
	fmt.Printf("init\tzero_size\ttoo_large=%v\n", errors.Is(err, filetransfer.ErrTooLarge))
	_, _, err = srv.InitUpload(ctx, 7, "", "huge.txt", 3<<20, "u1", 0)
	fmt.Printf("init\tover_max\ttoo_large=%v\n", errors.Is(err, filetransfer.ErrTooLarge))
	_, _, err = srv.InitUpload(ctx, 7, "", "over_ch.txt", (1<<20)+1, "u1", 0)
	fmt.Printf("init\tover_channel_quota\tquota=%v\n", errors.Is(err, filetransfer.ErrQuotaExceeded))
	_, _, err = srv.InitUpload(ctx, 0, "", "over_user.txt", (1<<20)+1, "u1", 10)
	fmt.Printf("init\tover_server_user_quota\tuploader_quota=%v\n", errors.Is(err, filetransfer.ErrUploaderQuotaExceeded))

	// Resumable upload fallback & channel quota cap
	srvRes := filetransfer.New(filetransfer.Config{
		Addr:           "127.0.0.1:0",
		RootDir:        tmpDir,
		ChannelQuotaMB: 1,
	}, newMemStore(), nil)
	_, _, off, res, err := srvRes.InitResumableUpload(ctx, 7, "", "badsum.bin", 100, "u1", 0, "not-a-sha256")
	fmt.Printf("resume\tbad_sha\toff=%d\tresumable=%v\tok=%v\n", off, res, err == nil)

	sum1 := hex.EncodeToString(func() []byte { s := sha256.Sum256([]byte("f1")); return s[:] }())
	_, _, off, res, err = srvRes.InitResumableUpload(ctx, 7, "", "f1.bin", 1<<20, "u1", 0, sum1)
	fmt.Printf("resume\twithin_ch_quota\toff=%d\tresumable=%v\tok=%v\n", off, res, err == nil)
	sum2 := hex.EncodeToString(func() []byte { s := sha256.Sum256([]byte("f2")); return s[:] }())
	_, _, off, res, err = srvRes.InitResumableUpload(ctx, 7, "", "f2.bin", 1<<20, "u2", 0, sum2)
	fmt.Printf("resume\tover_ch_quota_fallback\toff=%d\tresumable=%v\tok=%v\n", off, res, err == nil)

	// LinkRegistry HTTP & .vcx validation
	if err := os.MkdirAll(filepath.Join(tmpDir, "7"), 0o700); err != nil {
		panic(err)
	}
	if err := os.WriteFile(filepath.Join(tmpDir, "7", "shared.txt"), []byte("abcdef"), 0o600); err != nil {
		panic(err)
	}
	links := filetransfer.NewLinkRegistry(tmpDir)
	_, _, err = links.Create("7/shared.txt", "abc.vcx")
	fmt.Printf("link\tvcx_refused\t%v\n", errors.Is(err, filetransfer.ErrEncryptedAttachment))
	tok, _, err := links.Create("7/shared.txt", "shared.txt")
	if err != nil {
		panic(err)
	}
	for _, tc := range []struct {
		label, method, path, rng string
	}{
		{"ok", http.MethodGet, "/dl/" + tok, ""},
		{"range", http.MethodGet, "/dl/" + tok, "bytes=1-3"},
		{"post", http.MethodPost, "/dl/" + tok, ""},
		{"empty_tok", http.MethodGet, "/dl/", ""},
		{"upper_tok", http.MethodGet, "/dl/" + strings.ToUpper(tok), ""},
		{"extra_path", http.MethodGet, "/dl/" + tok + "/x", ""},
	} {
		req := httptest.NewRequest(tc.method, tc.path, nil)
		if tc.rng != "" {
			req.Header.Set("Range", tc.rng)
		}
		rec := httptest.NewRecorder()
		links.ServeHTTP(rec, req)
		body := strings.TrimSpace(rec.Body.String())
		fmt.Printf("link\t%s\t%d\t%s\t%s\n", tc.label, rec.Code, rec.Header().Get("Cache-Control"), body)
	}
}
