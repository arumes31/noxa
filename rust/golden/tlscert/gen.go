//go:build ignore

// Drives internal/tlscert and prints what it answers, one call per line
// with tabs between the fields. rust/tools/golden.sh compares the output
// with golden.txt next to this file, and the tests of noxa-tlscert repeat
// every line.
//
//	fingerprint  bytes (hex)             =>  FingerprintDER
//	curves                               =>  the ids of CurvePreferences, in order
//	make         layout  hosts           =>  ok description | error own inner
//	load         name                    =>  ok description | error own inner
//	leaf         name                    =>  error own inner (Leaf, NotAfter, ExpiresBy, Fingerprint alike)
//	expires      name  nanoseconds       =>  ExpiresBy(NotAfter + nanoseconds)
//	handshake    groups of the client    =>  the id both sides negotiated | refused
//	             (crypto/tls ignores the order of a list of groups and uses its own)
//
// A certificate is never the same bytes twice, so a line has what does
// not change: the description of a pair of files (see describe). hosts are
// hex, with commas between them, "-" for none. An error is the text of
// this package and, after a tab, the text it wraps. The folder of a call
// is written <dir>.
//
// Run from the repository root:
//
//	go run rust/golden/tlscert/gen.go
//	go run rust/golden/tlscert/gen.go -verify <folder>
//
// With NOXA_GOLDEN_IN set to a folder, the files Go made for every make
// and load line are left there as <name>/..., with the fingerprint Ensure
// returned in <name>/fingerprint, for the port to load. They are made anew
// on every run and protect nothing; no key is committed.
//
// With -verify it prints nothing and reads what the port made: for every
// make line that is ok the folder <layout>-<n>/ with the files of the pair,
// and in <layout>-<n>/made the two times (Unix seconds) around the port's
// call and the fingerprint it returned. Go must describe the pair as it
// describes its own, load it and get that fingerprint. handshakes.txt must
// name every handshake line twice, once for each side being the port.
//
// With -serve <folder> it is a TLS server with the pair of that folder: it
// prints its port, then answers every connection with the id of the group
// it negotiated, until its standard input ends. With -dial <address> it is
// a client that trusts -cert <file> alone and prints, for each further
// argument (group ids with commas), the id it negotiated or "refused".
package main

import (
	"bufio"
	"bytes"
	"crypto/ecdh"
	"crypto/ecdsa"
	"crypto/ed25519"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/rsa"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/asn1"
	"encoding/hex"
	"encoding/pem"
	"errors"
	"flag"
	"fmt"
	"io"
	"math/big"
	"net"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	"noxa/internal/tlscert"
)

// The lifetime tlscert gives a certificate (its certLifetime).
const lifetime = 10 * 365 * 24 * time.Hour

var (
	verify = flag.String("verify", "", "folder with the pairs the Rust port made")
	serve  = flag.String("serve", "", "folder with a pair: be a TLS server with it")
	dial   = flag.String("dial", "", "address: be a TLS client")
	trust  = flag.String("cert", "", "with -dial: the one certificate the client trusts")
	made   int
)

func line(fields ...string) {
	if *verify == "" {
		fmt.Println(strings.Join(fields, "\t"))
	}
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func stop(format string, args ...any) {
	fmt.Fprintf(os.Stderr, format+"\n", args...)
	os.Exit(1)
}

// failure is the two halves of an error, with the folder of the call
// written <dir>.
func failure(err error, dir string) string {
	own, inner := err.Error(), ""
	if wrapped := errors.Unwrap(err); wrapped != nil {
		inner = wrapped.Error()
		own = strings.TrimSuffix(own, inner)
	}
	return "error\t" + strings.ReplaceAll(own, dir, "<dir>") + "\t" + strings.ReplaceAll(inner, dir, "<dir>")
}

func hosts(list []string) string {
	if len(list) == 0 {
		return "-"
	}
	out := make([]string, len(list))
	for i, host := range list {
		out[i] = hex.EncodeToString([]byte(host))
	}
	return strings.Join(out, ",")
}

// A layout is how Ensure is called on a folder.
func layout(name, base string) (dir, certArg, keyArg, certFile, keyFile string) {
	switch name {
	case "default":
		dir = filepath.Join(base, "tls")
		return dir, "", "", filepath.Join(dir, "cert.pem"), filepath.Join(dir, "key.pem")
	case "explicit":
		certFile, keyFile = filepath.Join(base, "tls", "custom.crt"), filepath.Join(base, "tls", "custom.key")
	case "separate":
		certFile, keyFile = filepath.Join(base, "certs", "cert.pem"), filepath.Join(base, "private", "nested", "key.pem")
	default:
		panic("unknown layout " + name)
	}
	return "", certFile, keyFile, certFile, keyFile
}

func mode(path string) string {
	info, err := os.Stat(path)
	if err != nil {
		return "none"
	}
	return fmt.Sprintf("%o", info.Mode().Perm())
}

// blocks is the types of the PEM blocks of a file, and whether the file is
// byte for byte what Go's encoder writes for them.
func blocks(data []byte) (types string, ders [][]byte) {
	var names []string
	var again []byte
	for rest := data; ; {
		var block *pem.Block
		block, rest = pem.Decode(rest)
		if block == nil {
			break
		}
		names = append(names, block.Type)
		ders = append(ders, block.Bytes)
		again = append(again, pem.EncodeToMemory(&pem.Block{Type: block.Type, Bytes: block.Bytes})...)
	}
	form := "as Go writes it"
	if !bytes.Equal(again, data) {
		form = "not as Go writes it"
	}
	return strings.Join(names, ",") + " (" + form + ")", ders
}

// describe says everything about a pair of files that is the same for
// every pair Ensure makes with the same arguments. from and to are times
// before and after the call that made it.
func describe(base, certFile, keyFile string, from, to time.Time) string {
	var out []string
	add := func(name, value string) { out = append(out, name+"="+value) }

	certPEM, err := os.ReadFile(certFile)
	must(err)
	keyPEM, err := os.ReadFile(keyFile)
	must(err)
	certBlocks, certDERs := blocks(certPEM)
	keyBlocks, keyDERs := blocks(keyPEM)
	add("cert", certBlocks)
	add("key", keyBlocks)
	add("modes", mode(certFile)+"/"+mode(keyFile))
	var dirs []string
	for _, dir := range []string{filepath.Dir(certFile), filepath.Dir(keyFile), filepath.Dir(filepath.Dir(keyFile))} {
		if dir != base {
			dirs = append(dirs, mode(dir))
		}
	}
	add("dirs", strings.Join(dirs, "/"))
	var left []string
	for _, dir := range []string{filepath.Dir(certFile), filepath.Dir(keyFile)} {
		entries, err := os.ReadDir(dir)
		must(err)
		for _, entry := range entries {
			if path := filepath.Join(dir, entry.Name()); path != certFile && path != keyFile && entry.Name() != "made" && entry.Name() != "fingerprint" {
				left = append(left, entry.Name())
			}
		}
	}
	add("other files", strconv.Itoa(len(left)))

	if len(certDERs) != 1 || len(keyDERs) != 1 {
		return strings.Join(append(out, "not one block each"), " ")
	}
	leaf, err := x509.ParseCertificate(certDERs[0])
	if err != nil {
		return strings.Join(append(out, "leaf: "+err.Error()), " ")
	}
	add("version", strconv.Itoa(leaf.Version))
	serial := "positive, at most 128 bits"
	if leaf.SerialNumber.Sign() < 0 || leaf.SerialNumber.BitLen() > 128 {
		serial = leaf.SerialNumber.String()
	}
	add("serial", serial)
	add("signature", leaf.SignatureAlgorithm.String())
	add("issuer", hex.EncodeToString(leaf.RawIssuer))
	add("subject", hex.EncodeToString(leaf.RawSubject))
	add("subject text", leaf.Subject.String())
	window := "now - 1h to now + 10 * 365 days"
	if leaf.NotBefore.Before(from.Add(-time.Hour).Truncate(time.Second)) || leaf.NotBefore.After(to.Add(-time.Hour)) ||
		leaf.NotAfter.Before(from.Add(lifetime).Truncate(time.Second)) || leaf.NotAfter.After(to.Add(lifetime)) {
		window = leaf.NotBefore.UTC().Format(time.RFC3339) + " to " + leaf.NotAfter.UTC().Format(time.RFC3339) + ", made between " + from.UTC().Format(time.RFC3339) + " and " + to.UTC().Format(time.RFC3339)
	}
	add("valid", window)
	public := fmt.Sprintf("%T", leaf.PublicKey)
	if key, ok := leaf.PublicKey.(*ecdsa.PublicKey); ok {
		public = "ECDSA " + key.Curve.Params().Name
	}
	add("public key", public)
	add("key usage", strconv.Itoa(int(leaf.KeyUsage)))
	var usages []string
	for _, usage := range leaf.ExtKeyUsage {
		usages = append(usages, strconv.Itoa(int(usage)))
	}
	add("extended key usage", strings.Join(usages, ","))
	add("ca", fmt.Sprintf("%t,%t", leaf.BasicConstraintsValid, leaf.IsCA))
	var names []string
	for _, name := range leaf.DNSNames {
		names = append(names, strconv.Quote(name))
	}
	for _, ip := range leaf.IPAddresses {
		names = append(names, hex.EncodeToString(ip))
	}
	add("names", strings.Join(names, ","))
	// Every extension with its bytes, sorted: the order in the certificate
	// is not part of the description.
	var extensions []string
	for _, extension := range leaf.Extensions {
		extensions = append(extensions, fmt.Sprintf("%s:%t:%x", extension.Id, extension.Critical, extension.Value))
	}
	sort.Strings(extensions)
	add("extensions", strings.Join(extensions, ";"))

	// The key: SEC1 with the curve and the public key, as Go marshals it.
	sec1 := "SEC1 as Go writes it"
	if key, err := x509.ParseECPrivateKey(keyDERs[0]); err != nil {
		sec1 = "not SEC1: " + err.Error()
	} else if again, err := x509.MarshalECPrivateKey(key); err != nil || !bytes.Equal(again, keyDERs[0]) {
		sec1 = "SEC1, not as Go writes it"
	}
	add("key form", sec1)
	pair := "the key of the certificate"
	if _, err := tls.X509KeyPair(certPEM, keyPEM); err != nil {
		pair = err.Error()
	}
	add("pair", pair)
	return strings.Join(out, " ")
}

// workdir is a fresh folder for one line: under NOXA_GOLDEN_IN, where the
// port finds it, or a temporary one.
func workdir(name string) (base string, done func()) {
	if in := os.Getenv("NOXA_GOLDEN_IN"); in != "" && *verify == "" {
		base = filepath.Join(in, name)
		must(os.MkdirAll(base, 0o700))
		return base, func() {}
	}
	base, err := os.MkdirTemp("", "tlscert-")
	must(err)
	return base, func() { _ = os.RemoveAll(base) }
}

// make prints one first call of Ensure.
func makePair(layoutName string, list []string) {
	made++
	name := layoutName + "-" + strconv.Itoa(made)
	base, done := workdir(name)
	defer done()
	dir, certArg, keyArg, certFile, keyFile := layout(layoutName, base)
	from := time.Now()
	_, fingerprint, err := tlscert.Ensure(dir, certArg, keyArg, list)
	to := time.Now()
	if err != nil {
		entries, _ := os.ReadDir(base)
		line("make", layoutName, hosts(list), "=>", failure(err, base), "files left: "+strconv.Itoa(len(entries)))
		return
	}
	must(os.WriteFile(filepath.Join(base, "made"), fmt.Appendf(nil, "%d %d %s\n", from.Unix(), to.Unix()+1, fingerprint), 0o600))
	want := describe(base, certFile, keyFile, from, to)
	// The second call loads the pair and changes nothing.
	_, again, err := tlscert.Ensure(dir, certArg, keyArg, list)
	if err != nil || again != fingerprint || describe(base, certFile, keyFile, from, to) != want {
		panic("the second call of Ensure does not load the pair of the first")
	}
	line("make", layoutName, hosts(list), "=>", "ok", want)
	if *verify == "" {
		return
	}

	// What the port made for this line.
	theirs := filepath.Join(*verify, name)
	_, _, _, certFile, keyFile = layout(layoutName, theirs)
	record, err := os.ReadFile(filepath.Join(theirs, "made"))
	if err != nil {
		stop("no pair of the port for make line %d: %v", made, err)
	}
	fields := strings.Fields(string(record))
	if len(fields) != 3 {
		stop("%s/made: want two times and a fingerprint", theirs)
	}
	start, err1 := strconv.ParseInt(fields[0], 10, 64)
	end, err2 := strconv.ParseInt(fields[1], 10, 64)
	if err1 != nil || err2 != nil || end < start || time.Since(time.Unix(start, 0)) > time.Hour || time.Unix(end, 0).After(time.Now().Add(time.Second)) {
		stop("%s/made: the times %s and %s are not those of this run", theirs, fields[0], fields[1])
	}
	if got := describe(theirs, certFile, keyFile, time.Unix(start, 0), time.Unix(end, 999999999)); got != want {
		stop("make line %d: Go describes its own pair and the port's differently\n own: %s\nport: %s", made, want, got)
	}
	dir, certArg, keyArg, _, _ = layout(layoutName, theirs)
	if _, got, err := tlscert.Ensure(dir, certArg, keyArg, list); err != nil || got != fields[2] {
		stop("make line %d: Ensure loads the port's pair as %q, %v; the port says %q", made, got, err, fields[2])
	}
}

// certificate makes a certificate for a key as an operator might bring it.
func certificate(public, private any) []byte {
	template := &x509.Certificate{
		SerialNumber: big.NewInt(int64(made) + 7),
		Subject:      pkix.Name{CommonName: "an operator's certificate"},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(24 * time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		DNSNames:     []string{"noxa.test"},
	}
	der, err := x509.CreateCertificate(rand.Reader, template, template, public, private)
	must(err)
	return der
}

func block(kind string, der []byte) []byte {
	return pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: der})
}

// load prints one call of Ensure on files that are already there. prepare
// gets the folder with a pair Ensure made and the pair's bytes, and
// changes the files.
func load(name string, prepare func(dir string, certDER []byte, key *ecdsa.PrivateKey)) {
	base, done := workdir(name)
	defer done()
	cert, _, err := tlscert.Ensure(base, "", "", []string{"noxa.test"})
	must(err)
	prepare(base, cert.Certificate[0], cert.PrivateKey.(*ecdsa.PrivateKey))

	before := snapshot(base)
	loaded, fingerprint, err := tlscert.Ensure(base, "", "", []string{"other.test"})
	if after := snapshot(base); after != before {
		panic(name + ": Ensure changed files it was to load: " + before + " -> " + after)
	}
	if err != nil {
		line("load", name, "=>", failure(err, base))
		return
	}
	must(os.WriteFile(filepath.Join(base, "fingerprint"), []byte(fingerprint), 0o600))
	leaf, err := tlscert.Leaf(&loaded)
	must(err)
	if tlscert.FingerprintDER(leaf.Raw) != fingerprint {
		panic("the fingerprint is not that of the leaf")
	}
	notAfter, err := tlscert.NotAfter(&loaded)
	must(err)
	if !notAfter.Equal(leaf.NotAfter) {
		panic("NotAfter is not the leaf's")
	}
	line("load", name, "=>", "ok",
		fmt.Sprintf("chain=%d subject=%x names=%s signer=%T", len(loaded.Certificate), leaf.RawSubject, strings.Join(leaf.DNSNames, ","), loaded.PrivateKey))
	for _, nanoseconds := range []int64{-1, 0, 1} {
		expired, err := tlscert.ExpiresBy(&loaded, notAfter.Add(time.Duration(nanoseconds)))
		must(err)
		line("expires", name, strconv.FormatInt(nanoseconds, 10), "=>", strconv.FormatBool(expired))
	}
}

// snapshot is the names, kinds, modes and contents of a folder.
func snapshot(dir string) string {
	var out []string
	must(filepath.Walk(dir, func(path string, info os.FileInfo, err error) error {
		must(err)
		if info.Name() == "fingerprint" {
			return nil
		}
		entry := path + " " + info.Mode().String()
		if info.Mode().IsRegular() {
			data, err := os.ReadFile(path)
			must(err)
			entry += " " + tlscert.FingerprintDER(data)
		}
		out = append(out, entry)
		return nil
	}))
	return strings.Join(out, "\n")
}

func write(path string, data []byte) { must(os.WriteFile(path, data, 0o600)) }

func loads() {
	cert := func(dir string) string { return filepath.Join(dir, "cert.pem") }
	key := func(dir string) string { return filepath.Join(dir, "key.pem") }
	sec1 := func(k *ecdsa.PrivateKey) []byte {
		der, err := x509.MarshalECPrivateKey(k)
		must(err)
		return der
	}
	pkcs8 := func(k any) []byte {
		der, err := x509.MarshalPKCS8PrivateKey(k)
		must(err)
		return der
	}

	// What Ensure loads.
	load("sec1", func(string, []byte, *ecdsa.PrivateKey) {})
	load("pkcs8", func(dir string, _ []byte, k *ecdsa.PrivateKey) { write(key(dir), block("PRIVATE KEY", pkcs8(k))) })
	load("pkcs8-named-ec", func(dir string, _ []byte, k *ecdsa.PrivateKey) { write(key(dir), block("EC PRIVATE KEY", pkcs8(k))) })
	load("sec1-named-plain", func(dir string, _ []byte, k *ecdsa.PrivateKey) { write(key(dir), block("PRIVATE KEY", sec1(k))) })
	load("sec1-named-other", func(dir string, _ []byte, k *ecdsa.PrivateKey) { write(key(dir), block("ANY PRIVATE KEY", sec1(k))) })
	load("rsa-pkcs1", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := rsa.GenerateKey(rand.Reader, 2048)
		must(err)
		write(cert(dir), block("CERTIFICATE", certificate(&k.PublicKey, k)))
		write(key(dir), block("RSA PRIVATE KEY", x509.MarshalPKCS1PrivateKey(k)))
	})
	load("rsa-pkcs8", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := rsa.GenerateKey(rand.Reader, 2048)
		must(err)
		write(cert(dir), block("CERTIFICATE", certificate(&k.PublicKey, k)))
		write(key(dir), block("PRIVATE KEY", pkcs8(k)))
	})
	load("ed25519", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		public, private, err := ed25519.GenerateKey(rand.Reader)
		must(err)
		write(cert(dir), block("CERTIFICATE", certificate(public, private)))
		write(key(dir), block("PRIVATE KEY", pkcs8(private)))
	})
	load("p384", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := ecdsa.GenerateKey(elliptic.P384(), rand.Reader)
		must(err)
		write(cert(dir), block("CERTIFICATE", certificate(&k.PublicKey, k)))
		write(key(dir), block("EC PRIVATE KEY", sec1(k)))
	})
	load("chain", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), append(block("CERTIFICATE", der), block("CERTIFICATE", certificate(&k.PublicKey, k))...))
	})
	load("chain-second-broken", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		write(cert(dir), append(block("CERTIFICATE", der), block("CERTIFICATE", []byte{1, 2, 3})...))
	})
	load("text-around", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), []byte("Bag Attributes\n    friendlyName: noxa\nsubject=CN = noxa\n\n"+string(block("CERTIFICATE", der))+"\nthe end\n"))
		write(key(dir), []byte("Bag Attributes\n    localKeyID: 01\n"+string(block("EC PRIVATE KEY", sec1(k)))+"\n\n"))
	})
	load("crlf", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), bytes.ReplaceAll(block("CERTIFICATE", der), []byte("\n"), []byte("\r\n")))
		write(key(dir), bytes.ReplaceAll(block("EC PRIVATE KEY", sec1(k)), []byte("\n"), []byte("\r\n")))
	})
	load("no-last-newline", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), bytes.TrimRight(block("CERTIFICATE", der), "\n"))
		write(key(dir), bytes.TrimRight(block("EC PRIVATE KEY", sec1(k)), "\n"))
	})
	load("one-line", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		unwrap := func(data []byte) []byte {
			lines := strings.Split(strings.TrimRight(string(data), "\n"), "\n")
			return []byte(lines[0] + "\n" + strings.Join(lines[1:len(lines)-1], "") + "\n" + lines[len(lines)-1] + "\n")
		}
		write(cert(dir), unwrap(block("CERTIFICATE", der)))
		write(key(dir), unwrap(block("EC PRIVATE KEY", sec1(k))))
	})
	load("headers", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Headers: map[string]string{"Comment": "noxa"}, Bytes: der}))
		write(key(dir), pem.EncodeToMemory(&pem.Block{Type: "EC PRIVATE KEY", Headers: map[string]string{"Comment": "noxa"}, Bytes: sec1(k)}))
	})
	load("parameters-first", func(dir string, _ []byte, k *ecdsa.PrivateKey) {
		// As `openssl ecparam -genkey` writes it: the curve, then the key.
		write(key(dir), append(block("EC PARAMETERS", []byte{0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07}), block("EC PRIVATE KEY", sec1(k))...))
	})
	load("both-in-both", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		both := append(block("EC PRIVATE KEY", sec1(k)), block("CERTIFICATE", der)...)
		write(cert(dir), both)
		write(key(dir), append(block("CERTIFICATE", der), block("EC PRIVATE KEY", sec1(k))...))
	})
	load("key-0400", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { must(os.Chmod(key(dir), 0o400)) })
	load("key-0700", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { must(os.Chmod(key(dir), 0o700)) })
	load("cert-0600", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { must(os.Chmod(cert(dir), 0o600)) })
	// Symbolic links are followed; the mode checked is the target's, and a
	// link to nothing is a missing file (no new pair over half of one).
	link := func(path, target string) {
		must(os.Rename(path, filepath.Join(filepath.Dir(path), target)))
		must(os.Symlink(target, path))
	}
	load("key-symlink", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { link(key(dir), "key.real") })
	load("cert-symlink", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { link(cert(dir), "cert.real") })
	load("key-symlink-open", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		link(key(dir), "key.real")
		must(os.Chmod(filepath.Join(dir, "key.real"), 0o644))
	})
	load("key-symlink-dangling", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(key(dir)))
		must(os.Symlink("nowhere", key(dir)))
	})
	load("cert-symlink-dangling", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(cert(dir)))
		must(os.Symlink("nowhere", cert(dir)))
	})

	// What Ensure refuses. A pair of which one file is missing is not made
	// again, and nothing is changed (load panics otherwise).
	load("cert-missing", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { must(os.Remove(cert(dir))) })
	load("key-missing", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { must(os.Remove(key(dir))) })
	load("cert-missing-key-open", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(cert(dir)))
		must(os.Chmod(key(dir), 0o644))
	})
	load("key-missing-cert-folder", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(key(dir)))
		must(os.Remove(cert(dir)))
		must(os.Mkdir(cert(dir), 0o700))
	})
	load("cert-folder", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(cert(dir)))
		must(os.Mkdir(cert(dir), 0o700))
	})
	load("key-folder", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(key(dir)))
		must(os.Mkdir(key(dir), 0o700))
	})
	load("key-folder-open", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		must(os.Remove(key(dir)))
		must(os.Mkdir(key(dir), 0o755))
	})
	for _, open := range []os.FileMode{0o644, 0o640, 0o604, 0o610, 0o601, 0o660, 0o777, 0o620} {
		load(fmt.Sprintf("key-%04o", open), func(dir string, _ []byte, _ *ecdsa.PrivateKey) { must(os.Chmod(key(dir), open)) })
	}
	load("key-too-large", func(dir string, _ []byte, k *ecdsa.PrivateKey) {
		write(key(dir), append(block("EC PRIVATE KEY", sec1(k)), make([]byte, 1<<20)...))
	})
	load("key-largest", func(dir string, _ []byte, k *ecdsa.PrivateKey) {
		data := block("EC PRIVATE KEY", sec1(k))
		write(key(dir), append(data, bytes.Repeat([]byte("\n"), 1<<20-len(data))...))
	})
	load("cert-no-pem", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { write(cert(dir), []byte("not a certificate")) })
	load("key-no-pem", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { write(key(dir), []byte("not a key")) })
	load("both-empty", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		write(cert(dir), nil)
		write(key(dir), nil)
	})
	load("key-empty", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { write(key(dir), nil) })
	load("swapped", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), block("EC PRIVATE KEY", sec1(k)))
		write(key(dir), block("CERTIFICATE", der))
	})
	load("cert-other-blocks", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		write(cert(dir), append(block("X509 CRL", der), block("TRUSTED CERTIFICATE", der)...))
	})
	load("cert-two-keys", func(dir string, _ []byte, k *ecdsa.PrivateKey) {
		write(cert(dir), append(block("EC PRIVATE KEY", sec1(k)), block("PRIVATE KEY", pkcs8(k))...))
	})
	load("key-other-blocks", func(dir string, der []byte, k *ecdsa.PrivateKey) {
		write(key(dir), append(block("EC PARAMETERS", der), block("PRIVATE KEYS", sec1(k))...))
	})
	load("key-public", func(dir string, _ []byte, k *ecdsa.PrivateKey) {
		public, err := x509.MarshalPKIXPublicKey(&k.PublicKey)
		must(err)
		write(key(dir), block("PUBLIC KEY", public))
	})
	load("other-key", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
		must(err)
		write(key(dir), block("EC PRIVATE KEY", sec1(k)))
	})
	load("other-curve", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := ecdsa.GenerateKey(elliptic.P384(), rand.Reader)
		must(err)
		write(key(dir), block("EC PRIVATE KEY", sec1(k)))
	})
	load("key-x25519", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := ecdh.X25519().GenerateKey(rand.Reader)
		must(err)
		write(key(dir), block("PRIVATE KEY", pkcs8(k)))
	})
	load("other-kind", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		_, private, err := ed25519.GenerateKey(rand.Reader)
		must(err)
		write(key(dir), block("PRIVATE KEY", pkcs8(private)))
	})
	load("rsa-cert-ec-key", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := rsa.GenerateKey(rand.Reader, 2048)
		must(err)
		write(cert(dir), block("CERTIFICATE", certificate(&k.PublicKey, k)))
	})
	load("cert-not-der", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		write(cert(dir), block("CERTIFICATE", []byte{1, 2, 3}))
	})
	load("cert-cut", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		write(cert(dir), block("CERTIFICATE", der[:len(der)-1]))
	})
	load("cert-empty-block", func(dir string, _ []byte, _ *ecdsa.PrivateKey) { write(cert(dir), block("CERTIFICATE", nil)) })
	load("key-not-der", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		write(key(dir), block("EC PRIVATE KEY", []byte{1, 2, 3}))
	})
	load("key-cut", func(dir string, _ []byte, k *ecdsa.PrivateKey) {
		der := sec1(k)
		write(key(dir), block("EC PRIVATE KEY", der[:len(der)-1]))
	})
	load("pem-no-end", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		data := block("CERTIFICATE", der)
		write(cert(dir), data[:len(data)-len("-----END CERTIFICATE-----\n")])
	})
	load("pem-bad-base64", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		data := block("CERTIFICATE", der)
		data[40] = '!'
		write(cert(dir), data)
	})
	// A block whose END line has a colon is read as a header line.
	load("pem-colon-end-then-good", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		write(cert(dir), append([]byte("-----BEGIN X-----\n-----END A:B-----\n"), block("CERTIFICATE", der)...))
	})
	// Go reads an RSA key up to the end of its SEQUENCE and no further.
	load("rsa-key-then-more", func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
		k, err := rsa.GenerateKey(rand.Reader, 2048)
		must(err)
		outer := children(certificate(&k.PublicKey, k))
		tbs := children(outer[0])
		tbs[6] = seq(seq(oid(1, 2, 840, 113549, 1, 1, 1), []byte{5, 0}), bitString(0, append(x509.MarshalPKCS1PublicKey(&k.PublicKey), 0, 0)))
		write(cert(dir), block("CERTIFICATE", seq(seq(tbs...), outer[1], outer[2])))
		write(key(dir), block("RSA PRIVATE KEY", x509.MarshalPKCS1PrivateKey(k)))
	})
	load("pem-broken-then-good", func(dir string, der []byte, _ *ecdsa.PrivateKey) {
		broken := block("CERTIFICATE", der)
		broken[40] = '!'
		write(cert(dir), append(broken, block("CERTIFICATE", der)...))
	})
}

// leaves prints what Leaf and the functions on top of it refuse.
func leaves() {
	for _, test := range []struct {
		name  string
		chain [][]byte
	}{
		{"no chain", nil},
		{"empty", [][]byte{{}}},
		{"three bytes", [][]byte{{1, 2, 3}}},
		{"text", [][]byte{[]byte("not DER")}},
	} {
		cert := &tls.Certificate{Certificate: test.chain}
		_, err := tlscert.Leaf(cert)
		_, err2 := tlscert.NotAfter(cert)
		_, err3 := tlscert.ExpiresBy(cert, time.Now())
		_, err4 := tlscert.Fingerprint(cert)
		if err == nil || err2 == nil || err3 == nil || err4 == nil || err.Error() != err2.Error() || err.Error() != err3.Error() || err.Error() != err4.Error() {
			panic("Leaf, NotAfter, ExpiresBy and Fingerprint do not refuse alike")
		}
		chain := make([]string, len(test.chain))
		for i, der := range test.chain {
			chain[i] = hex.EncodeToString(der)
		}
		line("leaf", test.name, strings.Join(chain, ","), "=>", failure(err, "\x00"))
	}
	if _, err := tlscert.Leaf(nil); err == nil || err.Error() != "tlscert: certificate has no chain" {
		panic("Leaf(nil)")
	}
}

func groups(text string) []tls.CurveID {
	var out []tls.CurveID
	for _, field := range strings.Split(text, ",") {
		id, err := strconv.ParseUint(field, 10, 16)
		must(err)
		out = append(out, tls.CurveID(id))
	}
	return out
}

func ids(list []tls.CurveID) string {
	out := make([]string, len(list))
	for i, id := range list {
		out[i] = strconv.Itoa(int(id))
	}
	return strings.Join(out, ",")
}

// handshakeLines lists what a client can ask for. The server has
// CurvePreferences and TLS 1.3 only.
var handshakeLines = [][]tls.CurveID{
	tlscert.CurvePreferences(),
	{tls.X25519, tls.X25519MLKEM768},
	{tls.X25519},
	{tls.CurveP256},
	{tls.CurveP256, tls.X25519},
	{tls.CurveP384, tls.X25519},
	{tls.CurveP384},
	{tls.SecP256r1MLKEM768},
}

// handshakes prints what a Go client and a Go server with CurvePreferences
// negotiate.
func handshakes() {
	base, done := workdir("handshake")
	defer done()
	cert, _, err := tlscert.Ensure(base, "", "", nil)
	must(err)
	leaf, err := tlscert.Leaf(&cert)
	must(err)
	roots := x509.NewCertPool()
	roots.AddCert(leaf)
	listener := listen(cert)
	defer func() { _ = listener.Close() }()
	for _, offer := range handshakeLines {
		result := negotiate(listener.Addr().String(), roots, offer)
		if fields := strings.Fields(result); len(fields) == 2 {
			if fields[0] != fields[1] {
				panic("the two sides name different groups")
			}
			result = fields[0]
		}
		line("handshake", ids(offer), "=>", result)
	}
}

// listen is a TLS 1.3 server with CurvePreferences that answers every
// connection with the id of the group it negotiated.
func listen(cert tls.Certificate) net.Listener {
	listener, err := tls.Listen("tcp", "127.0.0.1:0", &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS13, CurvePreferences: tlscert.CurvePreferences()})
	must(err)
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			go func() {
				defer func() { _ = conn.Close() }()
				_ = conn.SetDeadline(time.Now().Add(20 * time.Second))
				if err := conn.(*tls.Conn).Handshake(); err != nil {
					return
				}
				_, _ = fmt.Fprintf(conn, "%d\n", conn.(*tls.Conn).ConnectionState().CurveID)
			}()
		}
	}()
	return listener
}

// negotiate is one handshake of a client that offers the groups and
// trusts the roots alone: the id the client negotiated and the id the
// server sent as its own, or "refused".
func negotiate(address string, roots *x509.CertPool, offer []tls.CurveID) string {
	conn, err := tls.DialWithDialer(&net.Dialer{Timeout: 20 * time.Second}, "tcp", address,
		&tls.Config{RootCAs: roots, ServerName: "localhost", MinVersion: tls.VersionTLS13, CurvePreferences: offer})
	if err != nil {
		return "refused"
	}
	defer func() { _ = conn.Close() }()
	_ = conn.SetDeadline(time.Now().Add(20 * time.Second))
	theirs, err := bufio.NewReader(conn).ReadString('\n')
	must(err)
	return strconv.Itoa(int(conn.ConnectionState().CurveID)) + " " + strings.TrimSpace(theirs)
}

// server is listen as a program: it prints its port and runs until its
// standard input ends.
func server(dir string) {
	cert, _, err := tlscert.Ensure(dir, "", "", nil)
	must(err)
	listener := listen(cert)
	fmt.Println(listener.Addr().(*net.TCPAddr).Port)
	_, _ = io.Copy(io.Discard, os.Stdin)
}

// client is negotiate as a program, once for each list of groups.
func client(address, certFile string, offers []string) {
	data, err := os.ReadFile(certFile)
	must(err)
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(data) {
		panic("no certificate in " + certFile)
	}
	for _, offer := range offers {
		fmt.Println(negotiate(address, roots, groups(offer)))
	}
}

func main() {
	flag.Parse()
	if *serve != "" {
		server(*serve)
		return
	}
	if *dial != "" {
		client(*dial, *trust, flag.Args())
		return
	}

	for _, input := range [][]byte{nil, {0}, []byte("a"), []byte("noxa"), bytes.Repeat([]byte{0xff}, 55), bytes.Repeat([]byte{0xff}, 56), bytes.Repeat([]byte("noxa"), 1000), {0x30, 0x03, 0x02, 0x01, 0x01}} {
		line("fingerprint", hex.EncodeToString(input), "=>", tlscert.FingerprintDER(input))
	}
	line("curves", "=>", ids(tlscert.CurvePreferences()))

	makePair("default", nil)
	makePair("default", []string{"noxa"})
	makePair("default", []string{"voice.example.test", "voice.example.test", ""})
	makePair("explicit", []string{"localhost", "127.0.0.1", "::1"})
	makePair("separate", []string{"noxa"})
	// Addresses and names as text: what is an address, what is a name, and
	// what counts as said twice.
	makePair("default", []string{
		"LOCALHOST", "10.1.2.3", "::ffff:1.2.3.4", "::FFFF:102:304", "2001:db8::1", "2001:DB8::1", "0:0:0:0:0:0:0:1", "127.0.0.1",
		"fe80::1%eth0", "010.1.1.1", "1.2.3", "1.2.3.4.5", "256.1.1.1", "0x7f.0.0.1", "1.2.3.4:443", "[::1]", "::", "0.0.0.0",
		"255.255.255.255", "::1.2.3.4", "1::", "1:2:3:4:5:6:7:8", "1:2:3:4:5:6:7::", "1:2:3:4:5:6:1.2.3.4", "::ffff:0:1.2.3.4",
		"64:ff9b::1.2.3.4", ":1", "1:::2", "12345::", "g::1", " 127.0.0.1", "127.0.0.1 ", "a b", "*.example.test",
		"xn--mnchen-3ya.example", "example.test.", ".", "_srv.example.test", "UPPER.Example.TEST", "a\tb", "10.1.2.3",
		"00:1::", "::00001", "1.2.3.-4", "+1.2.3.4", "noxa",
	})
	// A name that is not ASCII is refused, and nothing is written.
	makePair("default", []string{"voice.example.test", "münchen.example"})
	makePair("separate", []string{"ok.example", "é"})

	if *verify != "" {
		checkHandshakes()
		return
	}
	loads()
	strict()
	leaves()
	handshakes()
}

// checkHandshakes reads handshakes.txt of the port: for each handshake
// line, what a Go client negotiated with the port's server and what the
// port's client negotiated with a Go server, each as both sides saw it.
// It must say what Go says of itself.
func checkHandshakes() {
	data, err := os.ReadFile(filepath.Join(*verify, "handshakes.txt"))
	if err != nil {
		stop("the port did no handshake with Go: %v", err)
	}
	got := strings.Split(strings.TrimRight(string(data), "\n"), "\n")
	var want []string
	// The same lines as handshakes prints, from the same code.
	read, write, err := os.Pipe()
	must(err)
	stdout := os.Stdout
	os.Stdout, *verify = write, ""
	handshakes()
	_ = write.Close()
	os.Stdout = stdout
	own, err := io.ReadAll(read)
	must(err)
	for _, text := range strings.Split(strings.TrimRight(string(own), "\n"), "\n") {
		fields := strings.Split(text, "\t")
		result := fields[3]
		if result != "refused" {
			result += " " + result
		}
		want = append(want, "go server, port client\t"+fields[1]+"\t"+result, "port server, go client\t"+fields[1]+"\t"+result)
	}
	sort.Strings(got)
	sort.Strings(want)
	if strings.Join(got, "\n") != strings.Join(want, "\n") {
		stop("the handshakes of the port with Go:\n%s\nGo with Go:\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
}

// --- certificates Go's x509.ParseCertificate or tls.X509KeyPair refuse

// tlv is one DER element.
func tlv(tag byte, parts ...[]byte) []byte {
	content := bytes.Join(parts, nil)
	n := len(content)
	var length []byte
	switch {
	case n < 0x80:
		length = []byte{byte(n)}
	case n < 0x100:
		length = []byte{0x81, byte(n)}
	default:
		length = []byte{0x82, byte(n >> 8), byte(n)}
	}
	return append(append([]byte{tag}, length...), content...)
}

func seq(parts ...[]byte) []byte { return tlv(0x30, parts...) }

// children is the elements inside one DER element.
func children(der []byte) [][]byte {
	var outer asn1.RawValue
	_, err := asn1.Unmarshal(der, &outer)
	must(err)
	var out [][]byte
	for rest := outer.Bytes; len(rest) > 0; {
		var v asn1.RawValue
		rest, err = asn1.Unmarshal(rest, &v)
		must(err)
		out = append(out, v.FullBytes)
	}
	return out
}

func oid(ids ...int) []byte {
	der, err := asn1.Marshal(asn1.ObjectIdentifier(ids))
	must(err)
	return der
}

func bitString(unused byte, data []byte) []byte { return tlv(3, append([]byte{unused}, data...)) }

func integer(n *big.Int) []byte {
	der, err := asn1.Marshal(n)
	must(err)
	return der
}

// fixedKey is a key of a curve that is the same on every run.
func fixedKey(curve elliptic.Curve, size int) *ecdsa.PrivateKey {
	scalar := bytes.Repeat([]byte{7}, size)
	scalar[0] = 0 // below the order of P-521 too
	k, err := ecdsa.ParseRawPrivateKey(curve, scalar)
	must(err)
	return k
}

// variant is a certificate of fixedKey(P256) changed in one place. It is
// signed with an Ed25519 key of a fixed seed, so it is the same bytes on
// every run; the changes break the signature, which nobody checks.
type variant struct {
	name string
	der  []byte
}

func variants() []variant {
	key := fixedKey(elliptic.P256(), 32)
	signer := ed25519.NewKeyFromSeed(bytes.Repeat([]byte{9}, 32))
	template := &x509.Certificate{
		SerialNumber: big.NewInt(7),
		Subject:      pkix.Name{CommonName: "a fixed certificate"},
		NotBefore:    time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC),
		NotAfter:     time.Date(2036, 1, 1, 0, 0, 0, 0, time.UTC),
		DNSNames:     []string{"noxa.test"},
	}
	base, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, signer)
	must(err)
	outer := children(base)
	tbs := children(outer[0])
	build := func(change func(tbs [][]byte) [][]byte) []byte {
		return seq(seq(change(append([][]byte(nil), tbs...))...), outer[1], outer[2])
	}
	withSPKI := func(spki []byte) []byte {
		return build(func(t [][]byte) [][]byte { t[6] = spki; return t })
	}
	point := func(k *ecdsa.PrivateKey) []byte {
		data, err := k.PublicKey.Bytes()
		must(err)
		return data
	}
	ec := oid(1, 2, 840, 10045, 2, 1)
	ecSPKI := func(curve []byte, data []byte) []byte { return withSPKI(seq(seq(ec, curve), bitString(0, data))) }
	p256 := point(key)
	rsaOID := oid(1, 2, 840, 113549, 1, 1, 1)
	null := []byte{5, 0}
	rsaKey := func(n, e *big.Int) []byte { return seq(integer(n), integer(e)) }
	modulus := new(big.Int).Lsh(big.NewInt(1), 1000)
	modulus.Add(modulus, big.NewInt(1))
	exts := children(tbs[7])
	list := children(exts[0])

	out := []variant{
		{"fixed", base},
		{"v4", build(func(t [][]byte) [][]byte { t[0] = []byte{0xa0, 3, 2, 1, 3}; return t })},
		{"v1-written", build(func(t [][]byte) [][]byte { t[0] = []byte{0xa0, 3, 2, 1, 0}; return t })},
		{"v2", build(func(t [][]byte) [][]byte { t[0] = []byte{0xa0, 3, 2, 1, 1}; return t })},
		{"serial-negative", build(func(t [][]byte) [][]byte { t[1] = []byte{2, 1, 0xf9}; return t })},
		{"serial-zero", build(func(t [][]byte) [][]byte { t[1] = []byte{2, 1, 0}; return t })},
		{"serial-not-minimal", build(func(t [][]byte) [][]byte { t[1] = []byte{2, 2, 0, 7}; return t })},
		{"serial-20-bytes", build(func(t [][]byte) [][]byte { t[1] = tlv(2, bytes.Repeat([]byte{0x7f}, 20)); return t })},
		{"signature-algorithms-differ", build(func(t [][]byte) [][]byte { t[2] = seq(oid(1, 2, 840, 10045, 4, 3, 2)); return t })},
		{"extension-twice", build(func(t [][]byte) [][]byte {
			t[7] = tlv(0xa3, seq(append(list, list[len(list)-1])...))
			return t
		})},
		{"ec-secp256k1", ecSPKI(oid(1, 3, 132, 0, 10), p256)},
		{"ec-p384-named", ecSPKI(oid(1, 3, 132, 0, 34), p256)},
		{"ec-null", ecSPKI(null, p256)},
		{"ec-no-parameters", withSPKI(seq(seq(ec), bitString(0, p256)))},
		{"ec-parameters-not-oid", ecSPKI(tlv(6), p256)},
		{"ec-unused-bits", withSPKI(seq(seq(ec, oid(1, 2, 840, 10045, 3, 1, 7)), bitString(1, p256)))},
		{"ec-unused-bits-zero", withSPKI(seq(seq(ec, oid(1, 2, 840, 10045, 3, 1, 7)), bitString(1, append(p256, 0))))},
		{"ec-compressed", ecSPKI(oid(1, 2, 840, 10045, 3, 1, 7), append([]byte{2 + p256[64]&1}, p256[1:33]...))},
		{"ec-empty", ecSPKI(oid(1, 2, 840, 10045, 3, 1, 7), nil)},
		{"ec-infinity", ecSPKI(oid(1, 2, 840, 10045, 3, 1, 7), []byte{0})},
		{"rsa-no-null", withSPKI(seq(seq(rsaOID), bitString(0, rsaKey(modulus, big.NewInt(65537)))))},
		{"rsa-negative-modulus", withSPKI(seq(seq(rsaOID, null), bitString(0, rsaKey(big.NewInt(-5), big.NewInt(65537)))))},
		{"rsa-zero-modulus", withSPKI(seq(seq(rsaOID, null), bitString(0, rsaKey(big.NewInt(0), big.NewInt(65537)))))},
		{"rsa-zero-exponent", withSPKI(seq(seq(rsaOID, null), bitString(0, rsaKey(modulus, big.NewInt(0)))))},
		{"rsa-huge-exponent", withSPKI(seq(seq(rsaOID, null), bitString(0, rsaKey(modulus, new(big.Int).Lsh(big.NewInt(1), 64)))))},
		{"rsa-modulus-not-minimal", withSPKI(seq(seq(rsaOID, null), bitString(0, seq([]byte{2, 2, 0, 5}, integer(big.NewInt(3))))))},
		{"rsa-cut", withSPKI(seq(seq(rsaOID, null), bitString(0, rsaKey(modulus, big.NewInt(3))[:5])))},
		{"rsa-not-sequence", withSPKI(seq(seq(rsaOID, null), bitString(0, integer(modulus))))},
		{"ed25519-short", withSPKI(seq(seq(oid(1, 3, 101, 112)), bitString(0, make([]byte, 31))))},
		{"ed25519-parameters", withSPKI(seq(seq(oid(1, 3, 101, 112), null), bitString(0, make([]byte, 32))))},
		{"x25519", withSPKI(seq(seq(oid(1, 3, 101, 110)), bitString(0, bytes.Repeat([]byte{5}, 32))))},
		{"x25519-short", withSPKI(seq(seq(oid(1, 3, 101, 110)), bitString(0, bytes.Repeat([]byte{5}, 31))))},
		{"x25519-parameters", withSPKI(seq(seq(oid(1, 3, 101, 110), null), bitString(0, bytes.Repeat([]byte{5}, 32))))},
		{"dsa", withSPKI(seq(seq(oid(1, 2, 840, 10040, 4, 1), seq(integer(big.NewInt(23)), integer(big.NewInt(11)), integer(big.NewInt(4)))), bitString(0, integer(big.NewInt(8)))))},
		{"dsa-zero", withSPKI(seq(seq(oid(1, 2, 840, 10040, 4, 1), seq(integer(big.NewInt(23)), integer(big.NewInt(0)), integer(big.NewInt(4)))), bitString(0, integer(big.NewInt(8)))))},
		{"dsa-no-parameters", withSPKI(seq(seq(oid(1, 2, 840, 10040, 4, 1)), bitString(0, integer(big.NewInt(8)))))},
		{"dsa-key-not-integer", withSPKI(seq(seq(oid(1, 2, 840, 10040, 4, 1), seq(integer(big.NewInt(23)), integer(big.NewInt(11)), integer(big.NewInt(4)))), bitString(0, null)))},
		{"mldsa44", withSPKI(seq(seq(oid(2, 16, 840, 1, 101, 3, 4, 3, 17)), bitString(0, make([]byte, 1312))))},
		{"mldsa65-short", withSPKI(seq(seq(oid(2, 16, 840, 1, 101, 3, 4, 3, 18)), bitString(0, make([]byte, 1312))))},
		{"mldsa87-parameters", withSPKI(seq(seq(oid(2, 16, 840, 1, 101, 3, 4, 3, 19), null), bitString(0, make([]byte, 2592))))},
		{"unknown-algorithm", withSPKI(seq(seq(oid(1, 2, 3, 4)), bitString(0, p256)))},
	}
	for _, curve := range []struct {
		name  string
		curve elliptic.Curve
		size  int
		oid   []byte
	}{
		{"p224", elliptic.P224(), 28, oid(1, 3, 132, 0, 33)},
		{"p256", elliptic.P256(), 32, oid(1, 2, 840, 10045, 3, 1, 7)},
		{"p384", elliptic.P384(), 48, oid(1, 3, 132, 0, 34)},
		{"p521", elliptic.P521(), 66, oid(1, 3, 132, 0, 35)},
	} {
		good := point(fixedKey(curve.curve, curve.size))
		offCurve := append([]byte(nil), good...)
		offCurve[len(offCurve)-1] ^= 1
		xTooLarge := append([]byte(nil), good...)
		copy(xTooLarge[1:1+curve.size], bytes.Repeat([]byte{0xff}, curve.size))
		yTooLarge := append([]byte(nil), good...)
		copy(yTooLarge[1+curve.size:], bytes.Repeat([]byte{0xff}, curve.size))
		out = append(out,
			variant{curve.name, ecSPKI(curve.oid, good)},
			variant{curve.name + "-off-curve", ecSPKI(curve.oid, offCurve)},
			variant{curve.name + "-x-too-large", ecSPKI(curve.oid, xTooLarge)},
			variant{curve.name + "-y-too-large", ecSPKI(curve.oid, yTooLarge)},
			variant{curve.name + "-one-byte-more", ecSPKI(curve.oid, append(good, 0))},
		)
	}
	return out
}

// strict prints, for each variant, what Ensure answers with fixedKey(P256)
// as the key, and, for each Go cannot parse, what Leaf and the functions
// on top of it say.
func strict() {
	key, err := x509.MarshalECPrivateKey(fixedKey(elliptic.P256(), 32))
	must(err)
	for _, v := range variants() {
		load("strict-"+v.name, func(dir string, _ []byte, _ *ecdsa.PrivateKey) {
			write(filepath.Join(dir, "cert.pem"), block("CERTIFICATE", v.der))
			write(filepath.Join(dir, "key.pem"), block("EC PRIVATE KEY", key))
		})
		cert := &tls.Certificate{Certificate: [][]byte{v.der}}
		if _, err := tlscert.Leaf(cert); err != nil {
			_, err2 := tlscert.NotAfter(cert)
			_, err3 := tlscert.ExpiresBy(cert, time.Now())
			_, err4 := tlscert.Fingerprint(cert)
			if err2 == nil || err3 == nil || err4 == nil || err.Error() != err2.Error() || err.Error() != err3.Error() || err.Error() != err4.Error() {
				panic("Leaf, NotAfter, ExpiresBy and Fingerprint do not refuse alike")
			}
			line("leaf", "strict-"+v.name, hex.EncodeToString(v.der), "=>", failure(err, "\x00"))
		}
	}
}
