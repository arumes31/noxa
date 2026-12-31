//! UDP receives that behave the same on every platform.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Mutex;
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

#[cfg(windows)]
use rustix::event::{PollFd, PollFlags, poll};

/// Blocking UDP socket whose receive waits for a limited time, so that a media
/// loop can run its timers in between.
///
/// On Windows a datagram that arrives while a receive with a socket read timeout
/// gives up can be lost, and its length is written to the stack after the call
/// has returned. There the socket never blocks and the wait is separate.
#[derive(Debug)]
pub struct TimedUdpSocket {
    socket: UdpSocket,
    #[cfg(windows)]
    read_timeout: Duration,
    write_timeout: Mutex<Option<Duration>>,
}

impl TimedUdpSocket {
    /// Takes over `socket`. A send has no time limit until one is set.
    pub fn new(socket: UdpSocket, read_timeout: Duration) -> io::Result<Self> {
        #[cfg(windows)]
        socket.set_nonblocking(true)?;
        #[cfg(not(windows))]
        socket.set_read_timeout(Some(read_timeout))?;
        Ok(Self {
            socket,
            #[cfg(windows)]
            read_timeout,
            write_timeout: Mutex::new(None),
        })
    }

    #[must_use]
    pub fn get_ref(&self) -> &UdpSocket {
        &self.socket
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Limits later sends, in whole milliseconds.
    pub fn set_write_timeout(&self, timeout: Duration) {
        let timeout = Duration::from_millis(timeout.as_millis().max(1) as u64);
        let mut current = self.write_timeout.lock().unwrap_or_else(|e| e.into_inner());
        if *current == Some(timeout) {
            return;
        }
        #[cfg(not(windows))]
        if self.socket.set_write_timeout(Some(timeout)).is_err() {
            return;
        }
        *current = Some(timeout);
    }

    /// Returns `WouldBlock` or `TimedOut` when nothing arrived in time.
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        #[cfg(windows)]
        return self.wait(PollFlags::IN, Some(self.read_timeout), || {
            self.socket.recv_from(buf)
        });
        #[cfg(not(windows))]
        self.socket.recv_from(buf)
    }

    pub fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
        #[cfg(windows)]
        return self.wait(
            PollFlags::OUT,
            *self.write_timeout.lock().unwrap_or_else(|e| e.into_inner()),
            || self.socket.send_to(data, addr),
        );
        #[cfg(not(windows))]
        self.socket.send_to(data, addr)
    }

    /// Runs `call` and, while it would block, waits up to `timeout` for `events`.
    #[cfg(windows)]
    fn wait<T>(
        &self,
        events: PollFlags,
        timeout: Option<Duration>,
        mut call: impl FnMut() -> io::Result<T>,
    ) -> io::Result<T> {
        let mut deadline = None;
        loop {
            match call() {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            let limit = match timeout {
                None => None,
                Some(timeout) => {
                    let now = Instant::now();
                    let left = deadline
                        .get_or_insert(now + timeout)
                        .saturating_duration_since(now);
                    if left.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    Some(left.try_into().map_err(io::Error::other)?)
                }
            };
            poll(&mut [PollFd::new(&self.socket, events)], limit.as_ref())?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const READ_TIMEOUT: Duration = Duration::from_millis(5);

    /// A receive that times out must not take a datagram with it.
    #[test]
    fn no_packet_is_lost_around_the_read_timeout() {
        const SOCKETS: usize = 8;
        const PACKETS: usize = 1000;
        let received: usize = std::thread::scope(|scope| {
            let sockets: Vec<_> = (0..SOCKETS)
                .map(|_| {
                    let socket =
                        TimedUdpSocket::new(UdpSocket::bind("127.0.0.1:0").unwrap(), READ_TIMEOUT)
                            .unwrap();
                    let to = socket.get_ref().local_addr().unwrap();
                    let sender = scope.spawn(move || {
                        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
                        for _ in 0..PACKETS {
                            sender.send_to(b"packet", to).unwrap();
                            // Close to the read timeout, so that both meet often.
                            std::thread::sleep(READ_TIMEOUT);
                        }
                    });
                    scope.spawn(move || {
                        let mut buf = [0u8; 64];
                        let mut received = 0;
                        let mut last = Instant::now();
                        while !sender.is_finished() || last.elapsed() < Duration::from_millis(500) {
                            match socket.recv_from(&mut buf) {
                                Ok(_) => {
                                    received += 1;
                                    last = Instant::now();
                                }
                                Err(err) => assert!(matches!(
                                    err.kind(),
                                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                                )),
                            }
                        }
                        received
                    })
                })
                .collect();
            sockets.into_iter().map(|s| s.join().unwrap()).sum()
        });
        assert_eq!(received, SOCKETS * PACKETS);
    }
}
