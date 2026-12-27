//go:build ignore

// Drives internal/webpush and prints what it answers, one call per line with
// tabs between the fields. rust/tools/golden.sh compares the output with
// golden.txt next to this file, and the tests of noxa-webpush repeat every
// line.
//
//	const         name                              =>  value
//	status_error  status                            =>  retryable  error_text
//	retry_after   now_rfc3339  header (hex)         =>  nanos
//	validate      endpoint (hex)  p256dh  auth      =>  ok | error text
//	encrypt_err   payload_len     p256dh  auth      =>  error text
//	encrypt       case_id  payload_spec             =>  ok body_len
//	vapid_err     case_id  subject (hex)            =>  error kind own
//	vapid_token   case_id  endpoint (hex)  now_sec  =>  ok header_json claims_json
//	send          status   retry_after (hex)  urgency  topic  ttl_sec  =>  ok | gone | status code retry_nanos retryable
//
// With NOXA_GOLDEN_IN set, Go leaves its generated UA keypair, encrypted
// ciphertexts, VAPID PEM key, and VAPID JWTs in that folder for the Rust test
// to decrypt and verify (no private keys are committed).
//
// With -verify <folder>, Go reads the ciphertexts, VAPID PEM key, and VAPID
// JWTs produced by the Rust port and decrypts / verifies every one using Go's
// RFC 8291 and RFC 8292 implementations.
//
// Run from the repository root:
//
//	go run rust/golden/webpush/gen.go
//	go run rust/golden/webpush/gen.go -verify <folder>
package main

import (
	"bytes"
	"context"
	"crypto/aes"
	"crypto/cipher"
	"crypto/ecdh"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/hkdf"
	"crypto/rand"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"flag"
	"fmt"
	"io"
	"math/big"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"noxa/internal/webpush"
)

var verify = flag.String("verify", "", "folder with ciphertexts and VAPID files the Rust port made")

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func stop(format string, args ...any) {
	fmt.Fprintf(os.Stderr, format+"\n", args...)
	os.Exit(1)
}

func h(b []byte) string { return hex.EncodeToString(b) }

func line(fields ...string) {
	if *verify == "" {
		fmt.Println(strings.Join(fields, "\t"))
	}
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

// payloadFor builds deterministic test payloads from a spec string.
func payloadFor(spec string) []byte {
	switch {
	case spec == "empty":
		return nil
	case strings.HasPrefix(spec, "hex:"):
		b, err := hex.DecodeString(strings.TrimPrefix(spec, "hex:"))
		must(err)
		return b
	case strings.HasPrefix(spec, "repeat:"):
		parts := strings.Split(strings.TrimPrefix(spec, "repeat:"), ":")
		byteVal, err := strconv.ParseUint(parts[0], 16, 8)
		must(err)
		count, err := strconv.Atoi(parts[1])
		must(err)
		return bytes.Repeat([]byte{byte(byteVal)}, count)
	default:
		panic("unknown payload spec: " + spec)
	}
}

// decryptRFC8291 is the user-agent side of RFC 8291 (aes128gcm).
func decryptRFC8291(uaPrivate *ecdh.PrivateKey, auth, body []byte) ([]byte, error) {
	if len(body) < 86+17 {
		return nil, errors.New("body too short")
	}
	salt := body[:16]
	rs := binary.BigEndian.Uint32(body[16:20])
	if rs != 4096 {
		return nil, fmt.Errorf("unexpected record size %d", rs)
	}
	idlen := int(body[20])
	if idlen != 65 || len(body) < 21+idlen+17 {
		return nil, fmt.Errorf("unexpected key id length %d", idlen)
	}
	asPublicBytes := body[21 : 21+idlen]
	ciphertext := body[21+idlen:]
	asPublic, err := ecdh.P256().NewPublicKey(asPublicBytes)
	if err != nil {
		return nil, err
	}
	shared, err := uaPrivate.ECDH(asPublic)
	if err != nil {
		return nil, err
	}
	info := append(append([]byte("WebPush: info\x00"), uaPrivate.PublicKey().Bytes()...), asPublicBytes...)
	ikm, err := hkdf.Key(sha256.New, shared, auth, string(info), 32)
	if err != nil {
		return nil, err
	}
	cek, err := hkdf.Key(sha256.New, ikm, salt, "Content-Encoding: aes128gcm\x00", 16)
	if err != nil {
		return nil, err
	}
	nonce, err := hkdf.Key(sha256.New, ikm, salt, "Content-Encoding: nonce\x00", 12)
	if err != nil {
		return nil, err
	}
	block, err := aes.NewCipher(cek)
	if err != nil {
		return nil, err
	}
	gcm, err := cipher.NewGCM(block)
	if err != nil {
		return nil, err
	}
	plain, err := gcm.Open(nil, nonce, ciphertext, nil)
	if err != nil {
		return nil, err
	}
	end := bytes.LastIndexByte(plain, 0x02)
	if end < 0 || len(bytes.Trim(plain[end+1:], "\x00")) != 0 {
		return nil, errors.New("missing final-record delimiter")
	}
	return plain[:end], nil
}

func verifyES256(token string, pub *ecdsa.PublicKey) ([]byte, []byte, error) {
	parts := strings.Split(token, ".")
	if len(parts) != 3 {
		return nil, nil, errors.New("token does not have 3 parts")
	}
	hdrBytes, err := base64.RawURLEncoding.DecodeString(parts[0])
	if err != nil {
		return nil, nil, err
	}
	claimsBytes, err := base64.RawURLEncoding.DecodeString(parts[1])
	if err != nil {
		return nil, nil, err
	}
	sig, err := base64.RawURLEncoding.DecodeString(parts[2])
	if err != nil || len(sig) != 64 {
		return nil, nil, errors.New("invalid ES256 signature encoding")
	}
	digest := sha256.Sum256([]byte(parts[0] + "." + parts[1]))
	if !ecdsa.Verify(pub, digest[:], new(big.Int).SetBytes(sig[:32]), new(big.Int).SetBytes(sig[32:])) {
		return nil, nil, errors.New("ES256 signature verification failed")
	}
	return hdrBytes, claimsBytes, nil
}

var encryptCases = []struct {
	id   string
	spec string
}{
	{"empty", "empty"},
	{"hello", "hex:" + hex.EncodeToString([]byte("hello"))},
	{"json", "hex:" + hex.EncodeToString([]byte(`{"kind":"dm","title":"New message"}`))},
	{"binary-delims", "hex:00020200ff0200"},
	{"max-payload", "repeat:41:" + strconv.Itoa(webpush.MaxPayload)},
}

var vapidTokenCases = []struct {
	id       string
	endpoint string
	nowSec   int64
}{
	{"https-default", "https://push.example/send/abc", 1793966400},
	{"https-port", "https://push.example:8443/send/abc?x=1", 1793966400},
	{"https-explicit-443", "https://push.example:443/send", 1793966400},
	{"https-ipv6", "https://[2001:db8::1]:9443/send", 1793966400},
}

func runVerify(dir string) {
	// 1. Decrypt every ciphertext Rust created using Go's RFC 8291 decryptor.
	uaRaw, err := os.ReadFile(filepath.Join(dir, "ua.key"))
	if err != nil {
		stop("missing ua.key: %v", err)
	}
	auth, err := os.ReadFile(filepath.Join(dir, "auth.bin"))
	if err != nil {
		stop("missing auth.bin: %v", err)
	}
	uaPriv, err := ecdh.P256().NewPrivateKey(uaRaw)
	if err != nil {
		stop("invalid ua.key from Rust: %v", err)
	}
	for _, tc := range encryptCases {
		body, err := os.ReadFile(filepath.Join(dir, "encrypt-"+tc.id+".bin"))
		if err != nil {
			stop("missing encrypt-%s.bin: %v", tc.id, err)
		}
		plain, err := decryptRFC8291(uaPriv, auth, body)
		if err != nil {
			stop("Go failed to decrypt Rust ciphertext %s: %v", tc.id, err)
		}
		want := payloadFor(tc.spec)
		if !bytes.Equal(plain, want) {
			stop("Go decrypted Rust ciphertext %s to %d bytes, want %d bytes", tc.id, len(plain), len(want))
		}
	}

	// 2. Load the VAPID PEM file Rust created, verify 0600 mode, PEM format,
	//    PublicKey, and every ES256 JWT Rust signed.
	vapidPath := filepath.Join(dir, "vapid.pem")
	info, err := os.Stat(vapidPath)
	if err != nil {
		stop("missing vapid.pem: %v", err)
	}
	if mode := info.Mode().Perm(); mode != 0o600 {
		stop("Rust vapid.pem mode = %o, want 600", mode)
	}
	pemBytes, err := os.ReadFile(vapidPath)
	if err != nil {
		stop("read vapid.pem: %v", err)
	}
	blk, rest := pem.Decode(pemBytes)
	if blk == nil || blk.Type != "EC PRIVATE KEY" || len(rest) != 0 {
		stop("Rust vapid.pem is not a single EC PRIVATE KEY PEM block")
	}
	ecKey, err := x509.ParseECPrivateKey(blk.Bytes)
	if err != nil {
		stop("Go failed to parse Rust vapid.pem SEC1 key: %v", err)
	}
	again, err := x509.MarshalECPrivateKey(ecKey)
	if err != nil || !bytes.Equal(again, blk.Bytes) {
		stop("Rust vapid.pem SEC1 DER does not match Go's MarshalECPrivateKey")
	}
	v, err := webpush.LoadOrCreateVAPID(vapidPath, "mailto:ops@example.com")
	if err != nil {
		stop("Go LoadOrCreateVAPID failed on Rust vapid.pem: %v", err)
	}
	pubWantBytes, err := os.ReadFile(filepath.Join(dir, "vapid.pub"))
	if err != nil {
		stop("missing vapid.pub: %v", err)
	}
	if pubWant := strings.TrimSpace(string(pubWantBytes)); v.PublicKey() != pubWant {
		stop("VAPID PublicKey mismatch: Go=%q Rust=%q", v.PublicKey(), pubWant)
	}
	for _, tc := range vapidTokenCases {
		tokBytes, err := os.ReadFile(filepath.Join(dir, "jwt-"+tc.id+".txt"))
		if err != nil {
			stop("missing jwt-%s.txt: %v", tc.id, err)
		}
		tok := strings.TrimSpace(string(tokBytes))
		hdr, claims, err := verifyES256(tok, &ecKey.PublicKey)
		if err != nil {
			stop("Go failed to verify Rust VAPID JWT %s: %v", tc.id, err)
		}
		if string(hdr) != `{"typ":"JWT","alg":"ES256"}` {
			stop("Rust JWT %s header = %s", tc.id, hdr)
		}
		// Compare against what Go's own Sender produces for the same endpoint & clock.
		var goAuth string
		sender := &webpush.Sender{
			VAPID: v,
			Now:   func() time.Time { return time.Unix(tc.nowSec, 0).UTC() },
			Client: &http.Client{Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
				goAuth = r.Header.Get("Authorization")
				return &http.Response{StatusCode: http.StatusCreated, Body: io.NopCloser(bytes.NewReader(nil)), Header: make(http.Header)}, nil
			})},
		}
		sub := webpush.Subscription{Endpoint: tc.endpoint, P256dh: uaPriv.PublicKey().Bytes(), Auth: auth}
		must(sender.Send(context.Background(), sub, webpush.Message{Payload: []byte("x")}))
		goTok := strings.TrimSuffix(strings.TrimPrefix(goAuth, "vapid t="), ", k="+v.PublicKey())
		_, goClaims, err := verifyES256(goTok, &ecKey.PublicKey)
		must(err)
		if !bytes.Equal(claims, goClaims) {
			stop("Rust JWT %s claims = %s, want %s", tc.id, claims, goClaims)
		}
	}
}

func main() {
	flag.Parse()
	if *verify != "" {
		runVerify(*verify)
		return
	}

	// 1. Constants
	line("const", "max_payload", "=>", strconv.Itoa(webpush.MaxPayload))
	line("const", "err_gone", "=>", webpush.ErrGone.Error())
	line("const", "urgency_normal", "=>", string(webpush.UrgencyNormal))
	line("const", "urgency_high", "=>", string(webpush.UrgencyHigh))

	// 2. StatusError
	for _, status := range []int{200, 201, 400, 401, 403, 404, 410, 429, 500, 502, 503, 504} {
		se := &webpush.StatusError{Status: status}
		line("status_error", strconv.Itoa(status), "=>", strconv.FormatBool(se.Retryable()), se.Error())
	}

	// Prepare a fresh temporary VAPID + UA subscription for in-memory Sender & Encrypt calls.
	tmpDir, err := os.MkdirTemp("", "webpush-golden-")
	must(err)
	defer func() { _ = os.RemoveAll(tmpDir) }()

	inDir := os.Getenv("NOXA_GOLDEN_IN")
	vapidDir := tmpDir
	if inDir != "" {
		vapidDir = inDir
	}
	vapidPath := filepath.Join(vapidDir, "vapid.pem")
	v, err := webpush.LoadOrCreateVAPID(vapidPath, "mailto:ops@example.com")
	must(err)

	uaPriv, err := ecdh.P256().GenerateKey(rand.Reader)
	must(err)
	uaPub := uaPriv.PublicKey().Bytes()
	auth := make([]byte, 16)
	_, err = rand.Read(auth)
	must(err)
	if inDir != "" {
		must(os.WriteFile(filepath.Join(inDir, "ua.key"), uaPriv.Bytes(), 0o600))
		must(os.WriteFile(filepath.Join(inDir, "ua.pub"), uaPub, 0o600))
		must(os.WriteFile(filepath.Join(inDir, "auth.bin"), auth, 0o600))
		must(os.WriteFile(filepath.Join(inDir, "vapid.pub"), []byte(v.PublicKey()+"\n"), 0o600))
	}

	// 3. Retry-After parsing (exercised through exported Sender.Send)
	now := time.Date(2026, 11, 6, 12, 0, 0, 0, time.UTC)
	for _, raw := range []string{
		"",
		"   ",
		"0",
		"1",
		"30",
		"+45",
		"-5",
		"600",
		"601",
		"999999999999",
		"99999999999999999999999999",
		"soon",
		"30s",
		"  30  ",
		"Fri, 06 Nov 2026 12:00:45 GMT",
		"Fri, 06 Nov 2026 12:15:00 GMT",
		"Fri, 06 Nov 2026 11:00:00 GMT",
		"Friday, 06-Nov-26 12:02:30 GMT",
		"Fri Nov  6 12:01:05 2026",
		"Fri, 06 Nov 2026 12:00:45 UTC",
	} {
		sender := &webpush.Sender{
			VAPID: v,
			Now:   func() time.Time { return now },
			Client: &http.Client{Transport: roundTripFunc(func(*http.Request) (*http.Response, error) {
				hdr := make(http.Header)
				if raw != "" {
					hdr.Set("Retry-After", raw)
				}
				return &http.Response{StatusCode: http.StatusTooManyRequests, Header: hdr, Body: io.NopCloser(bytes.NewReader(nil))}, nil
			})},
		}
		err := sender.Send(context.Background(), webpush.Subscription{Endpoint: "https://push.example/x", P256dh: uaPub, Auth: auth}, webpush.Message{Payload: []byte("x")})
		var se *webpush.StatusError
		if !errors.As(err, &se) {
			panic("expected StatusError")
		}
		line("retry_after", now.Format(time.RFC3339), h([]byte(raw)), "=>", strconv.FormatInt(se.RetryAfter.Nanoseconds(), 10))
	}

	// 4. Subscription.Validate
	// Build a valid P-256 point, plus invalid points.
	offCurve := make([]byte, 65)
	offCurve[0] = 0x04
	offCurve[32] = 1
	offCurve[64] = 1
	coordGEP := make([]byte, 65)
	coordGEP[0] = 0x04
	for i := 1; i < 65; i++ {
		coordGEP[i] = 0xff
	}
	compressed := make([]byte, 33)
	compressed[0] = 0x02
	copy(compressed[1:], uaPub[1:33])

	long1024 := "https://push.example/" + strings.Repeat("a", 1024-len("https://push.example/"))
	long1025 := long1024 + "b"

	type valCase struct {
		endpoint string
		keyKind  string
		key      []byte
		authLen  int
	}
	valCases := []valCase{
		{"https://push.example/send", "valid", uaPub, 16},
		{"HTTPS://push.example/send", "valid", uaPub, 16},
		{"https://push.example:8443/send?a=1", "valid", uaPub, 16},
		{"https://push.example/send#", "valid", uaPub, 16},
		{long1024, "valid", uaPub, 16},
		{long1025, "valid", uaPub, 16},
		{"https://push.example/send#frag", "valid", uaPub, 16},
		{"https://user:pass@push.example/send", "valid", uaPub, 16},
		{"https://@push.example/send", "valid", uaPub, 16},
		{"http://push.example/send", "valid", uaPub, 16},
		{"ftp://push.example/send", "valid", uaPub, 16},
		{"", "valid", uaPub, 16},
		{"https:///path", "valid", uaPub, 16},
		{"https://:443/path", "valid", uaPub, 16},
		{"https://push.example/\n", "valid", uaPub, 16},
		{"https://push.example/send", "empty", nil, 16},
		{"https://push.example/send", "short", []byte{4, 1, 2}, 16},
		{"https://push.example/send", "compressed", compressed, 16},
		{"https://push.example/send", "off-curve", offCurve, 16},
		{"https://push.example/send", "coord-ge-p", coordGEP, 16},
		{"https://push.example/send", "zeros", make([]byte, 65), 16},
		{"https://push.example/send", "valid", uaPub, 0},
		{"https://push.example/send", "valid", uaPub, 15},
		{"https://push.example/send", "valid", uaPub, 17},
	}
	for _, tc := range valCases {
		sub := webpush.Subscription{Endpoint: tc.endpoint, P256dh: tc.key, Auth: make([]byte, tc.authLen)}
		err := sub.Validate()
		res := "ok"
		if err != nil {
			res = "error\t" + err.Error()
		}
		line("validate", h([]byte(tc.endpoint)), tc.keyKind, strconv.Itoa(tc.authLen), "=>", res)
	}

	// 5. Encrypt error cases
	for _, tc := range []struct {
		payloadLen int
		keyKind    string
		key        []byte
		authLen    int
	}{
		{webpush.MaxPayload + 1, "valid", uaPub, 16},
		{10, "short", []byte{4, 1, 2}, 16},
		{10, "off-curve", offCurve, 16},
		{10, "valid", uaPub, 15},
		{10, "valid", uaPub, 17},
	} {
		sub := webpush.Subscription{Endpoint: "https://push.example/x", P256dh: tc.key, Auth: make([]byte, tc.authLen)}
		_, err := webpush.Encrypt(sub, make([]byte, tc.payloadLen))
		if err == nil {
			panic("expected Encrypt error")
		}
		line("encrypt_err", strconv.Itoa(tc.payloadLen), tc.keyKind, strconv.Itoa(tc.authLen), "=>", err.Error())
	}

	// 6. Encrypt round-trip cases (Go -> Rust via NOXA_GOLDEN_IN; Rust -> Go via -verify)
	for _, tc := range encryptCases {
		plain := payloadFor(tc.spec)
		sub := webpush.Subscription{Endpoint: "https://push.example/x", P256dh: uaPub, Auth: auth}
		body, err := webpush.Encrypt(sub, plain)
		must(err)
		dec, err := decryptRFC8291(uaPriv, auth, body)
		must(err)
		if !bytes.Equal(dec, plain) {
			panic("Go self-decrypt mismatch")
		}
		if inDir != "" {
			must(os.WriteFile(filepath.Join(inDir, "encrypt-"+tc.id+".bin"), body, 0o600))
		}
		line("encrypt", tc.id, tc.spec, "=>", "ok", strconv.Itoa(len(body)))
	}

	// 7. LoadOrCreateVAPID error cases
	errDir := filepath.Join(tmpDir, "vapid-err")
	must(os.MkdirAll(errDir, 0o700))
	must(os.WriteFile(filepath.Join(errDir, "not-pem.pem"), []byte("hello not pem"), 0o600))
	must(os.WriteFile(filepath.Join(errDir, "bad-der.pem"), pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: []byte{1, 2, 3}}), 0o600))
	p384Key, err := ecdsa.GenerateKey(elliptic.P384(), rand.Reader)
	must(err)
	p384DER, err := x509.MarshalECPrivateKey(p384Key)
	must(err)
	must(os.WriteFile(filepath.Join(errDir, "p384.pem"), pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Bytes: p384DER}), 0o600))
	p256Key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	must(err)
	pkcs8DER, err := x509.MarshalPKCS8PrivateKey(p256Key)
	must(err)
	must(os.WriteFile(filepath.Join(errDir, "pkcs8.pem"), pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: pkcs8DER}), 0o600))
	if inDir != "" {
		errInDir := filepath.Join(inDir, "vapid-err")
		must(os.MkdirAll(errInDir, 0o700))
		for _, name := range []string{"not-pem.pem", "bad-der.pem", "p384.pem", "pkcs8.pem"} {
			data, err := os.ReadFile(filepath.Join(errDir, name))
			must(err)
			must(os.WriteFile(filepath.Join(errInDir, name), data, 0o600))
		}
	}

	for _, tc := range []struct {
		id      string
		file    string
		subject string
	}{
		{"empty-subject", "unused.pem", ""},
		{"blank-subject", "unused.pem", "  \t "},
		{"not-pem", "not-pem.pem", "mailto:ops@example.com"},
		{"bad-der", "bad-der.pem", "mailto:ops@example.com"},
		{"p384", "p384.pem", "mailto:ops@example.com"},
		{"pkcs8", "pkcs8.pem", "mailto:ops@example.com"},
	} {
		path := filepath.Join(errDir, tc.file)
		_, err := webpush.LoadOrCreateVAPID(path, tc.subject)
		if err == nil {
			panic("expected LoadOrCreateVAPID error for " + tc.id)
		}
		norm := strings.ReplaceAll(err.Error(), path, "<path>")
		// For x509 parse errors, keep the exact package prefix ("webpush: <path>: ").
		if tc.id == "bad-der" || tc.id == "pkcs8" {
			prefix := "webpush: <path>: "
			if !strings.HasPrefix(norm, prefix) {
				panic("unexpected prefix: " + norm)
			}
			line("vapid_err", tc.id, h([]byte(tc.subject)), "=>", "prefix", prefix)
		} else {
			line("vapid_err", tc.id, h([]byte(tc.subject)), "=>", "exact", norm)
		}
	}

	// 8. VAPID JWT tokens (Go -> Rust via NOXA_GOLDEN_IN; Rust -> Go via -verify)
	for _, tc := range vapidTokenCases {
		var gotAuth string
		sender := &webpush.Sender{
			VAPID: v,
			Now:   func() time.Time { return time.Unix(tc.nowSec, 0).UTC() },
			Client: &http.Client{Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
				gotAuth = r.Header.Get("Authorization")
				return &http.Response{StatusCode: http.StatusCreated, Header: make(http.Header), Body: io.NopCloser(bytes.NewReader(nil))}, nil
			})},
		}
		sub := webpush.Subscription{Endpoint: tc.endpoint, P256dh: uaPub, Auth: auth}
		must(sender.Send(context.Background(), sub, webpush.Message{Payload: []byte("x")}))
		tok := strings.TrimSuffix(strings.TrimPrefix(gotAuth, "vapid t="), ", k="+v.PublicKey())
		parts := strings.Split(tok, ".")
		hdrBytes, err := base64.RawURLEncoding.DecodeString(parts[0])
		must(err)
		claimsBytes, err := base64.RawURLEncoding.DecodeString(parts[1])
		must(err)
		if inDir != "" {
			must(os.WriteFile(filepath.Join(inDir, "jwt-"+tc.id+".txt"), []byte(tok+"\n"), 0o600))
		}
		line("vapid_token", tc.id, h([]byte(tc.endpoint)), strconv.FormatInt(tc.nowSec, 10), "=>", "ok", string(hdrBytes), string(claimsBytes))
	}

	// 9. Sender.Send headers and status handling
	for _, tc := range []struct {
		status     int
		retryAfter string
		urgency    webpush.Urgency
		topic      string
		ttlSec     int
	}{
		{201, "", webpush.UrgencyHigh, "dm-1", 60},
		{200, "", webpush.UrgencyNormal, "", 0},
		{204, "", "", "t", -10},
		{404, "", "", "", 30},
		{410, "", "", "", 30},
		{429, "7", "", "", 30},
		{503, "99999", "", "", 30},
		{400, "", "", "", 30},
	} {
		var gotCT, gotCE, gotTTL, gotUrg, gotTopic string
		sender := &webpush.Sender{
			VAPID: v,
			Now:   func() time.Time { return now },
			Client: &http.Client{Transport: roundTripFunc(func(r *http.Request) (*http.Response, error) {
				gotCT = r.Header.Get("Content-Type")
				gotCE = r.Header.Get("Content-Encoding")
				gotTTL = r.Header.Get("TTL")
				gotUrg = r.Header.Get("Urgency")
				gotTopic = r.Header.Get("Topic")
				hdr := make(http.Header)
				if tc.retryAfter != "" {
					hdr.Set("Retry-After", tc.retryAfter)
				}
				return &http.Response{StatusCode: tc.status, Header: hdr, Body: io.NopCloser(bytes.NewReader(nil))}, nil
			})},
		}
		sub := webpush.Subscription{Endpoint: "https://push.example/send", P256dh: uaPub, Auth: auth}
		msg := webpush.Message{
			Payload: []byte("hello"),
			TTL:     time.Duration(tc.ttlSec) * time.Second,
			Urgency: tc.urgency,
			Topic:   tc.topic,
		}
		err := sender.Send(context.Background(), sub, msg)
		var out string
		switch {
		case err == nil:
			out = "ok"
		case errors.Is(err, webpush.ErrGone):
			out = "gone"
		default:
			var se *webpush.StatusError
			if !errors.As(err, &se) {
				panic(err)
			}
			out = fmt.Sprintf("status\t%d\t%d\t%t", se.Status, se.RetryAfter.Nanoseconds(), se.Retryable())
		}
		line("send", strconv.Itoa(tc.status), h([]byte(tc.retryAfter)), string(tc.urgency), tc.topic, strconv.Itoa(tc.ttlSec),
			"=>", gotCT, gotCE, gotTTL, gotUrg, gotTopic, out)
	}
}
