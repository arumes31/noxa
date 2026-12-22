package quicconn

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"io"
	"math/big"
	"net"
	"testing"
	"time"

	"github.com/quic-go/quic-go"
)

func testTLSConfig(t *testing.T) (*tls.Config, *tls.Config) {
	t.Helper()
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	tpl := &x509.Certificate{
		SerialNumber: big.NewInt(1),
		NotBefore:    time.Now().Add(-time.Minute),
		NotAfter:     time.Now().Add(time.Hour),
		IPAddresses:  []net.IP{net.ParseIP("127.0.0.1")},
	}
	der, err := x509.CreateCertificate(rand.Reader, tpl, tpl, pub, priv)
	if err != nil {
		t.Fatal(err)
	}
	cert := tls.Certificate{Certificate: [][]byte{der}, PrivateKey: priv}
	return &tls.Config{Certificates: []tls.Certificate{cert}, NextProtos: []string{ALPN}},
		&tls.Config{InsecureSkipVerify: true, NextProtos: []string{ALPN}} // #nosec G402 -- loopback test only
}

func TestConnRoundTripAndLocalClose(t *testing.T) {
	serverTLS, clientTLS := testTLSConfig(t)
	ln, err := quic.ListenAddr("127.0.0.1:0", serverTLS, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = ln.Close() }()

	ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
	defer cancel()

	serverDone := make(chan *Conn, 1)
	go func() {
		qconn, err := ln.Accept(ctx)
		if err != nil {
			serverDone <- nil
			return
		}
		stream, err := qconn.AcceptStream(ctx)
		if err != nil {
			_ = qconn.CloseWithError(0, "")
			serverDone <- nil
			return
		}
		serverDone <- New(qconn, stream)
	}()

	cqconn, err := quic.DialAddr(ctx, ln.Addr().String(), clientTLS, nil)
	if err != nil {
		t.Fatal(err)
	}
	cstream, err := cqconn.OpenStreamSync(ctx)
	if err != nil {
		_ = cqconn.CloseWithError(0, "")
		t.Fatal(err)
	}
	client := New(cqconn, cstream)
	defer func() { _ = client.Close() }()

	if _, err := client.Write([]byte("ping")); err != nil {
		t.Fatal(err)
	}
	server := <-serverDone
	if server == nil {
		t.Fatal("server accept failed")
	}
	defer func() { _ = server.Close() }()

	buf := make([]byte, 16)
	n, err := server.Read(buf)
	if err != nil || string(buf[:n]) != "ping" {
		t.Fatalf("server read = %q, %v", buf[:n], err)
	}
	if client.LocalAddr() == nil || client.RemoteAddr() == nil {
		t.Fatal("missing local or remote address")
	}

	// Peer receives final write before close completes, and local close is idempotent.
	if _, err := server.Write([]byte("bye")); err != nil {
		t.Fatal(err)
	}
	go func() { _ = server.Close() }()
	n, err = io.ReadFull(client, buf[:3])
	if err != nil || string(buf[:n]) != "bye" {
		t.Fatalf("client final read = %q, %v", buf[:n], err)
	}
	if err := client.Close(); err != nil {
		t.Fatalf("client close: %v", err)
	}
	if err := client.Close(); err != nil {
		t.Fatalf("second client close: %v", err)
	}
	if _, err := client.Read(buf); !errors.Is(err, net.ErrClosed) {
		t.Fatalf("read after local close = %v, want net.ErrClosed", err)
	}
}
