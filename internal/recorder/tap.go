// RTP taps: forward a recorded track's packets to ffmpeg's UDP input.
package recorder

import (
	"errors"
	"fmt"
	"net"
	"sync"
	"sync/atomic"
	"time"

	"github.com/pion/rtcp"
	"github.com/pion/rtp"
)

// Tap implements webrtc.TrackWriter, forwarding RTP packets to the ffmpeg
// process's UDP input.
type Tap struct {
	conn       *net.UDPConn
	addr       *net.UDPAddr
	lastSource atomic.Uint64 // SSRC + 1; zero means no packet was sent.

	closeOnce sync.Once
	closeErr  error
}

// BufferedTap is a bounded asynchronous RTP writer used by the video recorder.
// It owns packet copies because router packets are only valid during WriteRTP.
type BufferedTap struct {
	tap      *Tap
	maxBytes int
	queue    chan []byte
	abort    chan struct{}
	done     chan struct{}

	mu          sync.Mutex
	queued      int
	dropped     uint64
	writeErrors uint64
	closed      bool
	abortOnce   sync.Once
}

// NewBufferedTap creates a UDP tap with a bounded in-memory write ring.
func NewBufferedTap(port, maxBytes int) (*BufferedTap, error) {
	if maxBytes <= 0 {
		return nil, fmt.Errorf("recorder buffer size must be positive")
	}
	tap, err := NewTap(port)
	if err != nil {
		return nil, err
	}
	capacity := max(1, maxBytes/1200)
	b := &BufferedTap{
		tap: tap, maxBytes: maxBytes,
		queue: make(chan []byte, capacity), abort: make(chan struct{}), done: make(chan struct{}),
	}
	go b.writeLoop()
	return b, nil
}

// WriteRTP copies and queues a packet without waiting for the UDP consumer.
func (b *BufferedTap) WriteRTP(pkt *rtp.Packet) error {
	if pkt == nil {
		return ErrInvalidPacket
	}
	raw, err := pkt.Marshal()
	if err != nil {
		return err
	}
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed {
		return net.ErrClosed
	}
	if b.queued+len(raw) > b.maxBytes {
		b.dropped++
		return nil
	}
	select {
	case b.queue <- raw:
		b.queued += len(raw)
	default:
		b.dropped++
	}
	return nil
}

func (b *BufferedTap) writeLoop() {
	defer close(b.done)
	for {
		// Give abort priority over a ready queue so shutdown discards the
		// backlog instead of probabilistically draining thousands of packets.
		select {
		case <-b.abort:
			b.mu.Lock()
			b.queued = 0
			b.mu.Unlock()
			return
		default:
		}
		select {
		case <-b.abort:
			b.mu.Lock()
			b.queued = 0
			b.mu.Unlock()
			return
		case raw, ok := <-b.queue:
			if !ok {
				return
			}
			_, err := b.tap.conn.WriteToUDP(raw, b.tap.addr)
			if err == nil {
				var header rtp.Header
				if _, parseErr := header.Unmarshal(raw); parseErr == nil {
					b.tap.lastSource.Store(uint64(header.SSRC) + 1)
				}
			}
			b.mu.Lock()
			b.queued -= len(raw)
			if err != nil {
				b.writeErrors++
			}
			b.mu.Unlock()
		}
	}
}

// Dropped returns the number of packets discarded after the ring filled.
func (b *BufferedTap) Dropped() uint64 {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.dropped
}

// WriteErrors returns the number of queued packets that could not be written
// to the loopback UDP socket.
func (b *BufferedTap) WriteErrors() uint64 {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.writeErrors
}

// QueuedBytes reports the current bounded-ring occupancy.
func (b *BufferedTap) QueuedBytes() int {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.queued
}

// Close flushes queued packets, stops the writer, and releases its socket.
func (b *BufferedTap) Close() error {
	b.beginClose()
	<-b.done
	return b.tap.Close()
}

// Abort discards queued packets and releases the socket. Closing the socket
// first unblocks any in-flight UDP write, so recorder shutdown does not wait
// for the normal flush semantics of Close.
func (b *BufferedTap) Abort() error {
	if b == nil {
		return nil
	}
	b.beginClose()
	b.abortOnce.Do(func() { close(b.abort) })
	err := b.tap.Close()
	<-b.done
	// writeLoop exits immediately on abort, so explicitly drain the now-closed
	// channel to release references to every queued RTP byte slice.
	for range b.queue {
	}
	b.mu.Lock()
	b.queued = 0
	b.mu.Unlock()
	return err
}

func (b *BufferedTap) beginClose() {
	b.mu.Lock()
	if b.closed {
		b.mu.Unlock()
		return
	}
	b.closed = true
	close(b.queue)
	b.mu.Unlock()
}

// NewTap creates a Tap sending to 127.0.0.1:port.
func NewTap(port int) (*Tap, error) {
	if port < 1 || port > 65535 {
		return nil, fmt.Errorf("recorder destination port %d is outside 1..65535", port)
	}
	conn, err := net.ListenUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: 0})
	if err != nil {
		return nil, err
	}
	return &Tap{
		conn: conn,
		addr: &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1), Port: port},
	}, nil
}

// WriteRTP marshals the packet and sends it to the ffmpeg input.
func (t *Tap) WriteRTP(pkt *rtp.Packet) error {
	if pkt == nil {
		return ErrInvalidPacket
	}
	raw, err := pkt.Marshal()
	if err != nil {
		return err
	}
	if err := t.conn.SetWriteDeadline(time.Now().Add(25 * time.Millisecond)); err != nil {
		return err
	}
	_, err = t.conn.WriteToUDP(raw, t.addr)
	if err == nil {
		t.lastSource.Store(uint64(pkt.SSRC) + 1)
	}
	return err
}

// endInput sends RTCP BYE after the RTP socket has closed and all writers have
// drained. A separate bounded socket also works after an idle source stopped.
func (t *Tap) endInput() error {
	source := t.lastSource.Load()
	if source == 0 {
		return nil
	}
	// FFmpeg rejects packets shorter than an RTP header before checking RTCP.
	// The reason pads this single-source BYE beyond that twelve-byte minimum.
	packet, err := (&rtcp.Goodbye{Sources: []uint32{uint32((source - 1) & 0xffffffff)}, Reason: "recording stopped"}).Marshal()
	if err != nil {
		return err
	}
	conn, err := net.DialUDP("udp", nil, &net.UDPAddr{IP: t.addr.IP, Port: t.addr.Port + 1})
	if err != nil {
		return fmt.Errorf("opening recorder RTCP input: %w", err)
	}
	deadlineErr := conn.SetWriteDeadline(time.Now().Add(25 * time.Millisecond))
	if deadlineErr != nil {
		return errors.Join(deadlineErr, conn.Close())
	}
	_, err = conn.Write(packet)
	return errors.Join(err, conn.Close())
}

// Close releases the tap's socket.
func (t *Tap) Close() error {
	if t == nil {
		return nil
	}
	t.closeOnce.Do(func() {
		if t.conn != nil {
			t.closeErr = t.conn.Close()
		}
	})
	return t.closeErr
}
