//! Priority-gated, traffic-metered, fault-injectable UDP media socket
//! (`media_socket.go`, `media_socket_fault.go`, `media_dscp_*.go`,
//! `media_receive_buffer*.go`).

use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use noxa_traffic::Counter;

use crate::rtp::{MEDIA_SOCKET_WRITE_TIMEOUT, MILLISECOND};

/// Requested shared UDP send buffer size (4 MiB) (`media_socket.go`).
pub const MEDIA_SEND_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Requested shared UDP receive buffer size (4 MiB) (`media_receive_buffer.go`).
pub const MEDIA_RECEIVE_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Registered Opus payload type used to classify voice packets on the wire
/// without decrypting SRTP (`media_socket.go:mediaOpusPayloadType`).
pub const MEDIA_OPUS_PAYLOAD_TYPE: u8 = 111;
/// DSCP EF (46 << 2) IPv4 TOS value for voice packets (`media_dscp_linux.go`).
pub const VOICE_TOS: u8 = 46 << 2;

/// Reports whether an outgoing datagram is an (S)RTP Opus packet
/// (`media_socket.go:isVoiceRTP`).
///
/// STUN (0-3), DTLS (20-63), and RTCP (PT 200-206 -> 72-78 masked) never match.
pub fn is_voice_rtp(b: &[u8]) -> bool {
    b.len() >= 12 && (b[0] >> 6) == 2 && (b[1] & 0x7f) == MEDIA_OPUS_PAYLOAD_TYPE
}

struct GateWaiter {
    granted: bool,
}

#[derive(Default)]
struct GateState {
    busy: bool,
    high: VecDeque<Arc<(Mutex<GateWaiter>, Condvar)>>,
    low: VecDeque<Arc<(Mutex<GateWaiter>, Condvar)>>,
}

/// Priority write gate serializing shared UDP socket writes so waiting voice
/// packets always preempt waiting video/control packets (`media_socket.go:socketWriteGate`).
#[derive(Default)]
pub struct SocketWriteGate {
    state: Mutex<GateState>,
    write_timeout: Option<Duration>,
}

impl SocketWriteGate {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            write_timeout: Some(Duration::from_nanos(MEDIA_SOCKET_WRITE_TIMEOUT as u64)),
        }
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            write_timeout: Some(timeout),
        }
    }

    /// Acquires write ownership in strict priority order (`voice` first).
    pub fn acquire(&self, deadline: Instant, voice: bool) -> bool {
        let waiter = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.busy {
                st.busy = true;
                return true;
            }
            let w = Arc::new((Mutex::new(GateWaiter { granted: false }), Condvar::new()));
            if voice {
                st.high.push_back(Arc::clone(&w));
            } else {
                st.low.push_back(Arc::clone(&w));
            }
            w
        };

        let mut g = waiter.0.lock().unwrap_or_else(|e| e.into_inner());
        while !g.granted {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = waiter
                .1
                .wait_timeout(g, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
        if g.granted {
            return true;
        }
        drop(g);

        // Timed out: try removing ourselves from the queue.
        let removed = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = st.high.iter().position(|w| Arc::ptr_eq(w, &waiter)) {
                st.high.remove(pos);
                true
            } else if let Some(pos) = st.low.iter().position(|w| Arc::ptr_eq(w, &waiter)) {
                st.low.remove(pos);
                true
            } else {
                false
            }
        };
        if removed {
            return false;
        }
        // Ownership was granted concurrently with timeout; pass it on cleanly.
        let mut g = waiter.0.lock().unwrap_or_else(|e| e.into_inner());
        while !g.granted {
            g = waiter.1.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        drop(g);
        self.release();
        false
    }

    /// Releases write ownership to the highest-priority waiting writer.
    pub fn release(&self) {
        let next = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = st.high.pop_front().or_else(|| st.low.pop_front()) {
                Some(w)
            } else {
                st.busy = false;
                None
            }
        };
        if let Some(w) = next {
            let mut g = w.0.lock().unwrap_or_else(|e| e.into_inner());
            g.granted = true;
            w.1.notify_one();
        }
    }

    /// Executes `write` with bounded priority ownership.
    pub fn write_priority<F>(&self, voice: bool, write: F) -> io::Result<usize>
    where
        F: FnOnce(Duration) -> io::Result<usize>,
    {
        let budget = self.write_timeout.unwrap_or_else(|| {
            Duration::from_millis((MEDIA_SOCKET_WRITE_TIMEOUT / MILLISECOND) as u64)
        });
        let deadline = Instant::now() + budget;
        if !self.acquire(deadline, voice) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "i/o timeout"));
        }
        struct ReleaseGuard<'a>(&'a SocketWriteGate);
        impl Drop for ReleaseGuard<'_> {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let _guard = ReleaseGuard(self);
        let remaining = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        write(remaining)
    }
}

/// Optional datagram fault-injection hook (`media_socket_fault.go:mediaSocketFault`).
pub type MediaSocketFaultFn = Arc<dyn Fn(&[u8]) -> Result<(), io::Error> + Send + Sync>;

/// Optional datagram shaping/reordering hook (`media_socket_fault.go:mediaSocketShape`).
pub type MediaSocketShapeFn = Arc<
    dyn Fn(&[u8], SocketAddr, &dyn Fn(&[u8]) -> io::Result<()>) -> io::Result<()> + Send + Sync,
>;

/// Shared or per-peer UDP media socket with voice-priority serialization,
/// traffic metering, and chaos fault/shape hooks.
pub struct MediaUdpSocket {
    socket: RwLock<Option<UdpSocket>>,
    local_addr: SocketAddr,
    traffic: Option<Arc<Counter>>,
    gate: SocketWriteGate,
    last_write_timeout: Mutex<Option<Duration>>,
    /// Set after the socket refused a marked packet; voice then goes out unmarked.
    #[cfg(target_os = "linux")]
    dscp_disabled: std::sync::atomic::AtomicBool,
    fault: Mutex<Option<MediaSocketFaultFn>>,
    shape: Mutex<Option<MediaSocketShapeFn>>,
}

impl MediaUdpSocket {
    /// Binds a new UDP socket on `addr` with optional traffic metering.
    pub fn bind(addr: SocketAddr, traffic: Option<Arc<Counter>>) -> io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        let local_addr = socket.local_addr()?;
        socket.set_read_timeout(Some(Duration::from_millis(5)))?;
        // Room for paced video bursts, so a full kernel queue does not hold up
        // voice. The operating system may clamp it.
        if let Err(err) =
            socket2::SockRef::from(&socket).set_send_buffer_size(MEDIA_SEND_BUFFER_BYTES)
        {
            tracing::warn!(
                requested_bytes = MEDIA_SEND_BUFFER_BYTES,
                error = %err,
                "webrtc: UDP send buffer request failed"
            );
        }
        Ok(Self {
            socket: RwLock::new(Some(socket)),
            local_addr,
            traffic,
            gate: SocketWriteGate::new(),
            last_write_timeout: Mutex::new(None),
            #[cfg(target_os = "linux")]
            dscp_disabled: std::sync::atomic::AtomicBool::new(false),
            fault: Mutex::new(None),
            shape: Mutex::new(None),
        })
    }

    /// Asks for burst headroom on the shared socket and returns the size the
    /// operating system granted (`media_receive_buffer.go`).
    pub fn request_receive_buffer(&self) -> io::Result<usize> {
        let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
        let sock = guard
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "udp socket closed"))?;
        let sock = socket2::SockRef::from(sock);
        sock.set_recv_buffer_size(MEDIA_RECEIVE_BUFFER_BYTES)?;
        sock.recv_buffer_size()
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Explicitly closes and drops the underlying OS UDP socket so its bound
    /// port is released immediately even while `Arc<MediaUdpSocket>` handles
    /// are still retained.
    pub fn close(&self) {
        let _ = self
            .socket
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
        let sock = guard
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "udp socket closed"))?;
        sock.set_read_timeout(dur)
    }

    pub fn set_fault(&self, fault: Option<MediaSocketFaultFn>) {
        *self.fault.lock().unwrap_or_else(|e| e.into_inner()) = fault;
    }

    pub fn set_shape(&self, shape: Option<MediaSocketShapeFn>) {
        *self.shape.lock().unwrap_or_else(|e| e.into_inner()) = shape;
    }

    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let (n, from) = {
            let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
            let sock = guard
                .as_ref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "udp socket closed"))?;
            sock.recv_from(buf)?
        };
        if let Some(ref counter) = self.traffic {
            counter.record_in(n as i64);
        }
        Ok((n, from))
    }

    pub fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
        if let Some(fault) = self.fault.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            fault(data)?;
        }
        if let Some(shape) = self.shape.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            shape(data, addr, &|d| {
                self.send_raw(d, addr)?;
                Ok(())
            })?;
            return Ok(data.len());
        }
        self.send_raw(data, addr)
    }

    /// Sends a voice packet with DSCP EF. `None` means the caller must send it
    /// unmarked (`media_dscp_linux.go:writeVoiceMarked`).
    #[cfg(target_os = "linux")]
    fn send_voice_marked(
        &self,
        sock: &UdpSocket,
        data: &[u8],
        addr: SocketAddr,
    ) -> Option<io::Result<usize>> {
        use nix::errno::Errno;
        use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrIn, sendmsg};
        use std::os::fd::AsRawFd as _;
        use std::sync::atomic::Ordering;

        let SocketAddr::V4(dst) = addr else {
            return None;
        };
        if !self.local_addr.is_ipv4() || self.dscp_disabled.load(Ordering::Relaxed) {
            return None;
        }
        match sendmsg(
            sock.as_raw_fd(),
            &[io::IoSlice::new(data)],
            &[ControlMessage::Ipv4Tos(&VOICE_TOS)],
            MsgFlags::empty(),
            Some(&SockaddrIn::from(dst)),
        ) {
            Err(
                Errno::ENOPROTOOPT
                | Errno::EOPNOTSUPP
                | Errno::EINVAL
                | Errno::EAFNOSUPPORT
                | Errno::EPERM
                | Errno::EACCES,
            ) => {
                self.dscp_disabled.store(true, Ordering::Relaxed);
                None
            }
            result => Some(result.map_err(io::Error::from)),
        }
    }

    fn send_raw(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
        let voice = is_voice_rtp(data);
        let n = self.gate.write_priority(voice, |remaining| {
            let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
            let sock = guard
                .as_ref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "udp socket closed"))?;
            // Quantize to millisecond granularity so uncontended writes reuse
            // the cached socket write timeout without a per-packet setsockopt.
            let quantized = Duration::from_millis(remaining.as_millis().max(1) as u64);
            let mut cached = self
                .last_write_timeout
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *cached != Some(quantized) && sock.set_write_timeout(Some(quantized)).is_ok() {
                *cached = Some(quantized);
            }
            drop(cached);
            #[cfg(target_os = "linux")]
            if voice && let Some(result) = self.send_voice_marked(sock, data, addr) {
                return result;
            }
            sock.send_to(data, addr)
        })?;
        if let Some(ref counter) = self.traffic {
            counter.record_out(n as i64);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_rtp_classification() {
        let mut opus = [0u8; 12];
        opus[0] = 0x80;
        opus[1] = 0x80 | MEDIA_OPUS_PAYLOAD_TYPE;
        assert!(is_voice_rtp(&opus));

        let mut vp8 = [0u8; 12];
        vp8[0] = 0x80;
        vp8[1] = 96;
        assert!(!is_voice_rtp(&vp8));

        let stun = [0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 0, 0, 0, 0];
        assert!(!is_voice_rtp(&stun));

        assert!(!is_voice_rtp(&opus[..11]));
    }

    #[test]
    fn socket_asks_for_larger_buffers() {
        let plain = UdpSocket::bind("127.0.0.1:0").unwrap();
        let default = socket2::SockRef::from(&plain).recv_buffer_size().unwrap();
        let media = MediaUdpSocket::bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
        assert!(media.request_receive_buffer().unwrap() > default);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_voice_packets_carry_dscp_ef() {
        use nix::sys::socket::{
            ControlMessageOwned, MsgFlags, SockaddrIn, recvmsg, setsockopt, sockopt,
        };
        use std::os::fd::AsRawFd as _;

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        setsockopt(&receiver, sockopt::IpRecvTos, &true).unwrap();
        let media = MediaUdpSocket::bind("127.0.0.1:0".parse().unwrap(), None).unwrap();
        let mut packet = [0u8; 12];
        packet[0] = 0x80;
        for (payload_type, want) in [(MEDIA_OPUS_PAYLOAD_TYPE, VOICE_TOS), (96, 0)] {
            packet[1] = payload_type;
            media
                .send_to(&packet, receiver.local_addr().unwrap())
                .unwrap();
            let mut buf = [0u8; 64];
            let mut iov = [io::IoSliceMut::new(&mut buf)];
            let mut control = nix::cmsg_space!(u8);
            let msg = recvmsg::<SockaddrIn>(
                receiver.as_raw_fd(),
                &mut iov,
                Some(&mut control),
                MsgFlags::empty(),
            )
            .unwrap();
            let tos = msg.cmsgs().unwrap().find_map(|c| match c {
                ControlMessageOwned::Ipv4Tos(tos) => Some(tos),
                _ => None,
            });
            assert_eq!(tos, Some(want), "payload type {payload_type}");
        }
        assert!(
            !media
                .dscp_disabled
                .load(std::sync::atomic::Ordering::Relaxed)
        );
    }
}
