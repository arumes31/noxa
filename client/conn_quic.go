package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"net"
	"time"

	"github.com/quic-go/quic-go"

	"noxa/internal/quicconn"
	"noxa/internal/tlscert"
)

// quicHeadStart is how long QUIC is tried alone. A server without QUIC, or a
// network that drops UDP, costs a connect at most this much extra time.
const quicHeadStart = 300 * time.Millisecond

// pinnedDial is one transport attempt and what its handshake saw. Each attempt
// has its own, so two racing transports cannot mix their certificates.
type pinnedDial struct {
	conn        net.Conn
	err         error
	fingerprint string
	certDER     []byte
	firstSeen   bool
	notBefore   time.Time
	notAfter    time.Time
}

// tlsConfig checks the server certificate against the TOFU store on either
// transport and records it in d.
func (d *pinnedDial) tlsConfig(ks *knownServers, canonicalAddr string) *tls.Config {
	return &tls.Config{
		// #nosec G402 -- VerifyConnection enforces the TOFU pin on every full or resumed handshake.
		InsecureSkipVerify: true,
		MinVersion:         tls.VersionTLS13,
		CurvePreferences:   tlscert.CurvePreferences(),
		VerifyConnection: func(state tls.ConnectionState) error {
			if len(state.PeerCertificates) == 0 {
				return fmt.Errorf("server presented no TLS certificate")
			}
			leaf := state.PeerCertificates[0]
			d.fingerprint = tlscert.FingerprintDER(leaf.Raw)
			d.certDER = append(d.certDER[:0], leaf.Raw...)
			d.notBefore = leaf.NotBefore
			d.notAfter = leaf.NotAfter
			if ks == nil {
				return nil
			}
			status, err := ks.verify(canonicalAddr, d.fingerprint)
			if err != nil {
				return fmt.Errorf("TLS trust store unavailable: %w", err)
			}
			switch status {
			case trustUnknown:
				d.firstSeen = true
				return nil
			case trustMismatch:
				return errFingerprintMismatch
			default:
				return nil
			}
		},
	}
}

func dialPinnedTCP(ctx context.Context, addr string, ks *knownServers, canonicalAddr string) *pinnedDial {
	d := &pinnedDial{}
	dialer := &tls.Dialer{
		NetDialer: &net.Dialer{Timeout: 5 * time.Second},
		Config:    d.tlsConfig(ks, canonicalAddr),
	}
	d.conn, d.err = dialer.DialContext(ctx, "tcp", addr)
	return d
}

func dialPinnedQUIC(ctx context.Context, addr string, ks *knownServers, canonicalAddr string) *pinnedDial {
	d := &pinnedDial{}
	conf := d.tlsConfig(ks, canonicalAddr)
	conf.NextProtos = []string{quicconn.ALPN}
	// DialAddr sends from an unbound socket: after a network change the next
	// packet leaves from the new address and the server migrates the
	// connection to it, so the session survives without a reconnect.
	conn, err := quic.DialAddr(ctx, addr, conf, nil)
	if err != nil {
		d.err = err
		return d
	}
	stream, err := conn.OpenStreamSync(ctx)
	if err != nil {
		_ = conn.CloseWithError(0, "")
		d.err = err
		return d
	}
	d.conn = quicconn.New(conn, stream)
	return d
}

// dialPinned opens the secured control transport. QUIC goes first; TCP starts
// when QUIC fails or after quicHeadStart, and the first completed handshake
// wins. The other attempt is cancelled before the caller sends anything, so
// only one transport ever authenticates. A trust failure on QUIC is final,
// like one on TCP. Once TCP is running its result decides: an unreachable
// server fails as fast as it did before QUIC.
func dialPinned(ctx context.Context, addr string, ks *knownServers, canonicalAddr string, useQUIC bool) *pinnedDial {
	if !useQUIC {
		return dialPinnedTCP(ctx, addr, ks, canonicalAddr)
	}
	quicCtx, quicCancel := context.WithCancel(ctx)
	quicLate := false
	defer func() {
		if !quicLate {
			quicCancel()
		}
	}()
	ctx, cancel := context.WithCancel(ctx)
	defer cancel() // aborts the losing handshake; an established winner is unaffected
	quicDone := make(chan *pinnedDial, 1)
	tcpDone := make(chan *pinnedDial, 1)
	discard := func(late <-chan *pinnedDial) {
		go func() {
			if d := <-late; d.conn != nil {
				_ = d.conn.Close()
			}
		}()
	}
	go func() { quicDone <- dialPinnedQUIC(quicCtx, addr, ks, canonicalAddr) }()
	headStart := time.NewTimer(quicHeadStart)
	defer headStart.Stop()
	select {
	case d := <-quicDone:
		if d.err == nil || errors.Is(d.err, errFingerprintMismatch) || errors.Is(d.err, errTrustStoreUnavailable) {
			return d
		}
		return dialPinnedTCP(ctx, addr, ks, canonicalAddr)
	case <-headStart.C:
	}
	go func() { tcpDone <- dialPinnedTCP(ctx, addr, ks, canonicalAddr) }()
	select {
	case d := <-quicDone:
		if d.err != nil && !errors.Is(d.err, errFingerprintMismatch) && !errors.Is(d.err, errTrustStoreUnavailable) {
			return <-tcpDone
		}
		cancel()
		discard(tcpDone)
		return d
	case d := <-tcpDone:
		// An aborted QUIC handshake holds one of the server's pre-auth slots
		// until it times out there, so give it a moment to finish and close.
		quicLate = true
		abort := time.AfterFunc(2*time.Second, quicCancel)
		go func() {
			late := <-quicDone
			abort.Stop()
			quicCancel()
			if late.conn != nil {
				_ = late.conn.Close()
			}
		}()
		return d
	}
}
