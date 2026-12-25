package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"net"
	"strings"
	"syscall"
	"time"

	"github.com/quic-go/quic-go"

	"noxa/internal/quicconn"
)

// quicHeadStart is how long QUIC is tried alone. A server without QUIC, or a
// network that drops UDP, costs a connect at most this much extra time.
var quicHeadStart = 300 * time.Millisecond // var so a test can widen it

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
	// quic-go wraps a verifier error in a generic transport error, so keep the
	// verifier's own error: a trust failure must stay recognisable.
	verify := conf.VerifyConnection
	trust := make(chan error, 1)
	conf.VerifyConnection = func(state tls.ConnectionState) error {
		err := verify(state)
		if err != nil {
			select {
			case trust <- err:
			default:
			}
		}
		return err
	}
	// DialAddr sends from an unbound socket: after a network change the next
	// packet leaves from the new address and the server can migrate the
	// connection to it, so the session can survive without a reconnect.
	conn, err := quic.DialAddr(ctx, addr, conf, nil)
	if err != nil {
		select {
		case err = <-trust:
		default:
		}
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
	// The QUIC attempt follows the caller's cancellation only until the race is
	// decided; a losing attempt then gets its own short life to close properly.
	quicCtx, quicCancel := context.WithCancel(context.WithoutCancel(ctx))
	stopFollowing := context.AfterFunc(ctx, quicCancel)
	quicLate := false
	defer func() {
		if !quicLate {
			stopFollowing()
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
	final := func(d *pinnedDial) bool {
		return d.err == nil || errors.Is(d.err, errFingerprintMismatch) || errors.Is(d.err, errTrustStoreUnavailable)
	}
	go func() { quicDone <- dialPinnedQUIC(quicCtx, addr, ks, canonicalAddr) }()
	headStart := time.NewTimer(quicHeadStart)
	defer headStart.Stop()
	select {
	case d := <-quicDone:
		if final(d) {
			return d
		}
		return dialPinnedTCP(ctx, addr, ks, canonicalAddr)
	case <-headStart.C:
	}
	go func() { tcpDone <- dialPinnedTCP(ctx, addr, ks, canonicalAddr) }()
	select {
	case d := <-quicDone:
		if !final(d) {
			return <-tcpDone
		}
		cancel()
		discard(tcpDone)
		return d
	case d := <-tcpDone:
		if !final(d) {
			// TCP failed for an ordinary reason (blocked, refused): a QUIC
			// handshake close to done still wins, without delaying a dead
			// server's error by more than a second.
			wait := time.NewTimer(time.Second)
			defer wait.Stop()
			select {
			case q := <-quicDone:
				if final(q) {
					return q
				}
				return d
			case <-wait.C:
			}
		}
		// An aborted QUIC handshake holds one of the server's pre-auth slots
		// until it times out there, so give it a moment to finish and close.
		quicLate = true
		stopFollowing()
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

// readFailure names the transport and the error types and codes of a failed
// control read. The error text is left out: it carries both addresses.
func readFailure(conn net.Conn, err error) string {
	transport := "tcp"
	if _, ok := conn.(*quicconn.Conn); ok {
		transport = "quic"
	}
	var chain []string
	for e := err; e != nil; e = errors.Unwrap(e) {
		part := fmt.Sprintf("%T", e)
		switch v := e.(type) {
		case syscall.Errno:
			part += fmt.Sprintf("(%d)", uintptr(v))
		case *quic.TransportError:
			part += fmt.Sprintf("(code=%d remote=%t)", uint64(v.ErrorCode), v.Remote)
		case *quic.ApplicationError:
			part += fmt.Sprintf("(code=%d remote=%t)", uint64(v.ErrorCode), v.Remote)
		case *quic.StreamError:
			part += fmt.Sprintf("(code=%d remote=%t)", uint64(v.ErrorCode), v.Remote)
		}
		chain = append(chain, part)
	}
	return "transport=" + transport + " error=" + strings.Join(chain, "<")
}
