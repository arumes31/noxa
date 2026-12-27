//! Loopback UDP RTP taps and bounded asynchronous video ring (`tap.go`).

use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::Duration;

use noxa_webrtc::{MediaWriteError, RtcpGoodbye, RtpHeader, RtpPacket, TrackWriter};

use crate::{ErrorKind, RecorderError};

/// Loopback UDP RTP tap implementing [`noxa_webrtc::TrackWriter`] (`tap.go:Tap`).
pub struct Tap {
    socket: Mutex<Option<UdpSocket>>,
    addr: SocketAddrV4,
    last_source: AtomicU64, // SSRC + 1; 0 means no packet was sent
    closed: AtomicBool,
}

impl Tap {
    /// Creates a tap targeting `127.0.0.1:port` (`NewTap`).
    pub fn new(port: i32) -> Result<Self, RecorderError> {
        if !(1..=65535).contains(&port) {
            return Err(RecorderError::other(format!(
                "recorder destination port {port} is outside 1..65535"
            )));
        }
        let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| RecorderError::other(e.to_string()))?;
        Ok(Self {
            socket: Mutex::new(Some(sock)),
            addr: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port as u16),
            last_source: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        })
    }

    pub fn last_source(&self) -> u64 {
        self.last_source.load(Ordering::Relaxed)
    }

    /// Writes raw marshaled RTP bytes directly to the loopback UDP target.
    fn send_raw(&self, raw: &[u8]) -> io::Result<()> {
        let guard = self.socket.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref sock) = *guard else {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "use of closed network connection",
            ));
        };
        sock.set_write_timeout(Some(Duration::from_millis(25)))?;
        sock.send_to(raw, SocketAddr::V4(self.addr))?;
        Ok(())
    }

    /// Marshals and sends `pkt` to FFmpeg's UDP input (`Tap.WriteRTP`).
    pub fn write_rtp_packet(&self, pkt: Option<&RtpPacket>) -> Result<(), RecorderError> {
        let Some(pkt) = pkt else {
            return Err(RecorderError::sentinel(ErrorKind::InvalidPacket));
        };
        let raw = pkt
            .marshal()
            .map_err(|e| RecorderError::other(e.to_string()))?;
        self.send_raw(&raw)
            .map_err(|e| RecorderError::other(e.to_string()))?;
        self.last_source
            .store(u64::from(pkt.header.ssrc) + 1, Ordering::Relaxed);
        Ok(())
    }

    /// Sends an RTCP BYE packet to `127.0.0.1:(port + 1)` so FFmpeg's RTP
    /// demuxer finishes cleanly and writes container trailers (`Tap.endInput`).
    pub fn end_input(&self) -> Result<(), RecorderError> {
        let source = self.last_source.load(Ordering::Relaxed);
        if source == 0 {
            return Ok(());
        }
        let ssrc = ((source - 1) & 0xffff_ffff) as u32;
        let bye = RtcpGoodbye {
            sources: vec![ssrc],
            reason: "recording stopped".to_owned(),
        }
        .marshal()
        .map_err(|e| RecorderError::other(e.to_string()))?;
        let rtcp_port =
            self.addr.port().checked_add(1).ok_or_else(|| {
                RecorderError::other("opening recorder RTCP input: port overflow")
            })?;
        let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| RecorderError::other(format!("opening recorder RTCP input: {e}")))?;
        sock.set_write_timeout(Some(Duration::from_millis(25)))
            .map_err(|e| RecorderError::other(e.to_string()))?;
        sock.send_to(&bye, SocketAddrV4::new(*self.addr.ip(), rtcp_port))
            .map_err(|e| RecorderError::other(e.to_string()))?;
        Ok(())
    }

    /// Idempotently closes the underlying UDP socket (`Tap.Close`).
    pub fn close(&self) -> Result<(), RecorderError> {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let mut guard = self.socket.lock().unwrap_or_else(|e| e.into_inner());
            *guard = None;
        }
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl TrackWriter for Tap {
    fn write_rtp(&self, pkt: &RtpPacket) -> Result<(), MediaWriteError> {
        self.write_rtp_packet(Some(pkt))
            .map_err(|e| Box::new(e) as MediaWriteError)
    }
}

struct RingState {
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    dropped: u64,
    write_errors: u64,
    closed: bool,
    aborted: bool,
    exited: bool,
}

struct BufferedShared {
    tap: Arc<Tap>,
    max_bytes: usize,
    max_items: usize,
    state: Mutex<RingState>,
    wake: Condvar,
    done: Condvar,
}

struct BufferedWorkerExitGuard {
    shared: Arc<BufferedShared>,
}

impl Drop for BufferedWorkerExitGuard {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.exited = true;
        self.shared.done.notify_all();
    }
}

/// Bounded asynchronous RTP writer used for video recording (`tap.go:BufferedTap`).
pub struct BufferedTap {
    shared: Arc<BufferedShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
    worker_id: ThreadId,
}

impl BufferedTap {
    /// Creates a buffered UDP tap with a bounded `max_bytes` ring (`NewBufferedTap`).
    pub fn new(port: i32, max_bytes: i64) -> Result<Self, RecorderError> {
        if max_bytes <= 0 {
            return Err(RecorderError::other(
                "recorder buffer size must be positive",
            ));
        }
        let max_bytes = max_bytes as usize;
        let tap = Arc::new(Tap::new(port)?);
        let max_items = (max_bytes / 1200).max(1);
        let shared = Arc::new(BufferedShared {
            tap,
            max_bytes,
            max_items,
            state: Mutex::new(RingState {
                queue: VecDeque::new(),
                queued: 0,
                dropped: 0,
                write_errors: 0,
                closed: false,
                aborted: false,
                exited: false,
            }),
            wake: Condvar::new(),
            done: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            let _exit_guard = BufferedWorkerExitGuard {
                shared: Arc::clone(&worker_shared),
            };
            loop {
                let raw = {
                    let mut st = worker_shared
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    loop {
                        if st.aborted {
                            st.queue = VecDeque::new();
                            st.queued = 0;
                            return;
                        }
                        if let Some(item) = st.queue.pop_front() {
                            break item;
                        }
                        if st.closed {
                            return;
                        }
                        st = worker_shared
                            .wake
                            .wait(st)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                };
                let len = raw.len();
                let res = worker_shared.tap.send_raw(&raw);
                if res.is_ok()
                    && let Ok((hdr, _)) = RtpHeader::unmarshal(&raw)
                {
                    worker_shared
                        .tap
                        .last_source
                        .store(u64::from(hdr.ssrc) + 1, Ordering::Relaxed);
                }
                let mut st = worker_shared
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.queued = st.queued.saturating_sub(len);
                if res.is_err() {
                    st.write_errors += 1;
                }
            }
        });
        let worker_id = handle.thread().id();
        Ok(Self {
            shared,
            worker: Mutex::new(Some(handle)),
            worker_id,
        })
    }

    pub fn tap(&self) -> &Arc<Tap> {
        &self.shared.tap
    }

    /// Copies and queues an RTP packet without blocking on UDP (`BufferedTap.WriteRTP`).
    pub fn write_rtp_packet(&self, pkt: Option<&RtpPacket>) -> Result<(), RecorderError> {
        let Some(pkt) = pkt else {
            return Err(RecorderError::sentinel(ErrorKind::InvalidPacket));
        };
        let raw = pkt
            .marshal()
            .map_err(|e| RecorderError::other(e.to_string()))?;
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(RecorderError::other("use of closed network connection"));
        }
        if st.queued + raw.len() > self.shared.max_bytes || st.queue.len() >= self.shared.max_items
        {
            st.dropped += 1;
            return Ok(());
        }
        st.queued += raw.len();
        st.queue.push_back(raw);
        self.shared.wake.notify_one();
        Ok(())
    }

    pub fn dropped(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dropped
    }

    pub fn write_errors(&self) -> u64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_errors
    }

    pub fn queued_bytes(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queued
    }

    fn wait_worker_exit(&self) {
        if thread::current().id() == self.worker_id {
            return;
        }
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while !st.exited {
            st = self.shared.done.wait(st).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Flushes queued packets, stops the worker thread, and closes the UDP
    /// socket (`BufferedTap.Close`).
    pub fn close(&self) -> Result<(), RecorderError> {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            self.shared.wake.notify_all();
        }
        self.wait_worker_exit();
        self.shared.tap.close()
    }

    /// Discards queued packets immediately and releases the socket
    /// (`BufferedTap.Abort`).
    pub fn abort(&self) -> Result<(), RecorderError> {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.aborted = true;
            st.queue = VecDeque::new();
            st.queued = 0;
            self.shared.wake.notify_all();
        }
        let err = self.shared.tap.close();
        self.wait_worker_exit();
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.queue = VecDeque::new();
        st.queued = 0;
        err
    }
}

impl TrackWriter for BufferedTap {
    fn write_rtp(&self, pkt: &RtpPacket) -> Result<(), MediaWriteError> {
        self.write_rtp_packet(Some(pkt))
            .map_err(|e| Box::new(e) as MediaWriteError)
    }
}

impl Drop for BufferedTap {
    fn drop(&mut self) {
        let _ = self.abort();
    }
}
