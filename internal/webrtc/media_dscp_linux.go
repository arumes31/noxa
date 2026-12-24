//go:build linux

package webrtc

import (
	"errors"
	"net"
	"sync/atomic"
	"syscall"
	"unsafe"
)

// voiceTOS is DSCP EF (46) in the IPv4 TOS byte. Wi-Fi WMM maps it to the
// voice access category and Linux pfifo_fast maps it to the interactive band.
// Only Opus RTP is marked; video, RTCP, STUN and DTLS keep the default class.
const voiceTOS = 46 << 2

// mediaVoiceDSCP can be turned off if a deployment's network mishandles EF.
var mediaVoiceDSCP atomic.Bool

func init() { mediaVoiceDSCP.Store(true) }

var voiceTOSControl = func() []byte {
	b := make([]byte, syscall.CmsgSpace(4))
	// #nosec G103 -- builds a fixed IP_TOS control message in this owned, CmsgSpace-sized buffer.
	h := (*syscall.Cmsghdr)(unsafe.Pointer(&b[0]))
	h.Level = syscall.IPPROTO_IP
	h.Type = syscall.IP_TOS
	h.SetLen(syscall.CmsgLen(4))
	// #nosec G103 -- the 4-byte TOS value sits inside the same owned control buffer (CmsgLen(4) <= len(b)).
	*(*int32)(unsafe.Pointer(&b[syscall.CmsgLen(0)])) = voiceTOS
	return b
}()

// voiceDSCP remembers that per-packet marking failed on a socket so voice is
// never put at risk by marking: any non-timeout failure disables it and the
// packet is resent unmarked by the caller.
type voiceDSCP struct{ disabled atomic.Bool }

type udpMsgWriter interface {
	WriteMsgUDP(b, oob []byte, addr *net.UDPAddr) (n, oobn int, err error)
	LocalAddr() net.Addr
}

func writeVoiceMarked(d *voiceDSCP, conn net.PacketConn, b []byte, addr net.Addr) (int, bool, error) {
	if !mediaVoiceDSCP.Load() || d.disabled.Load() {
		return 0, false, nil
	}
	// Any UDP socket (or metering wrapper around one) that can send control
	// messages; an implementation that cannot mark fails once and disables it.
	udp, ok := conn.(udpMsgWriter)
	dst, isUDP := addr.(*net.UDPAddr)
	if !ok || !isUDP || dst.IP.To4() == nil {
		return 0, false, nil
	}
	local, ok := udp.LocalAddr().(*net.UDPAddr)
	if !ok || (local.IP != nil && !local.IP.IsUnspecified() && local.IP.To4() == nil) {
		return 0, false, nil
	}
	n, _, err := udp.WriteMsgUDP(b, voiceTOSControl, dst)
	if err != nil {
		if errors.Is(err, syscall.ENOPROTOOPT) || errors.Is(err, syscall.EOPNOTSUPP) ||
			errors.Is(err, syscall.EINVAL) || errors.Is(err, syscall.EAFNOSUPPORT) ||
			errors.Is(err, syscall.EPERM) || errors.Is(err, syscall.EACCES) {
			d.disabled.Store(true)
			return 0, false, nil
		}
	}
	return n, true, err
}
