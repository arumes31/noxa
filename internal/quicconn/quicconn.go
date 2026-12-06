// Package quicconn adapts one QUIC connection carrying one bidirectional
// stream to a net.Conn, so the control protocol runs over it unchanged.
package quicconn

import (
	"errors"
	"io"
	"net"
	"os"
	"sync"
	"sync/atomic"
	"time"

	"github.com/quic-go/quic-go"
)

// ALPN is the application protocol of the control channel over QUIC.
const ALPN = "noxa-control/1"

// closeLinger bounds how long Close waits for the peer to read the last frames.
const closeLinger = 500 * time.Millisecond

// Conn is a net.Conn over a QUIC connection and its only stream.
type Conn struct {
	*quic.Stream
	conn      *quic.Conn
	peerDone  atomic.Bool
	closing   atomic.Bool
	closeOnce sync.Once
}

// New wraps conn and its control stream.
func New(conn *quic.Conn, stream *quic.Stream) *Conn {
	return &Conn{Stream: stream, conn: conn}
}

// note records that the stream ended and reports a local close the way a
// closed TCP connection does.
func (c *Conn) note(err error) error {
	switch {
	case err == nil:
	case c.closing.Load():
		return net.ErrClosed
	case !errors.Is(err, os.ErrDeadlineExceeded):
		c.peerDone.Store(true)
	}
	return err
}

func (c *Conn) Read(p []byte) (int, error) {
	n, err := c.Stream.Read(p)
	if errors.Is(err, io.EOF) && !c.closing.Load() {
		// The peer finished sending but may still read our last frames, so
		// Close must keep its linger.
		return n, err
	}
	return n, c.note(err)
}

func (c *Conn) Write(p []byte) (int, error) {
	n, err := c.Stream.Write(p)
	return n, c.note(err)
}

// Close unblocks pending reads and writes and ends the connection. Closing a
// QUIC connection discards stream data the peer has not read yet, so unless
// the peer already finished, Close first ends the stream and waits (bounded)
// for the peer to close: a final frame such as a login rejection or a goodbye
// then arrives like it does before a TCP close.
func (c *Conn) Close() error {
	c.closeOnce.Do(func() {
		c.closing.Store(true)
		if !c.peerDone.Load() {
			_ = c.SetWriteDeadline(time.Now()) // a stalled Write must not hold the close
			c.CancelRead(0)
			_ = c.Stream.Close()
			timer := time.NewTimer(closeLinger)
			defer timer.Stop()
			select {
			case <-c.conn.Context().Done():
			case <-timer.C:
			}
		}
		_ = c.conn.CloseWithError(0, "")
	})
	return nil
}

func (c *Conn) LocalAddr() net.Addr { return c.conn.LocalAddr() }

// RemoteAddr is the peer's current address. It changes when the peer migrates
// to another network path, and only after QUIC has validated that path.
func (c *Conn) RemoteAddr() net.Addr { return c.conn.RemoteAddr() }
