//! Synchronous stream abstraction with observable read-deadline ownership
//! (mirroring Go's `net.Conn` + `SetReadDeadline` + `clearE2EReadDeadline`).

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use noxa_netproto::{Frame, MessageType, WireEncode, encode, read_frame, write_frame};
use rustls::{ClientConnection, StreamOwned};

/// Control, ServerQuery, or file-transfer byte stream with explicit read
/// deadline ownership.
pub trait ControlStream: Read + Write + Send {
    fn set_read_deadline(&mut self, deadline: Option<Instant>) -> io::Result<()>;
    fn close(&mut self) -> io::Result<()>;
}

/// Plain TCP control stream enforcing true absolute read deadlines.
pub struct TcpControlStream {
    inner: TcpStream,
    read_deadline: Option<Instant>,
}

impl TcpControlStream {
    pub fn new(inner: TcpStream) -> Self {
        Self {
            inner,
            read_deadline: None,
        }
    }
}

impl Read for TcpControlStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.read_deadline {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "i/o timeout"));
            }
            let remaining = deadline
                .saturating_duration_since(now)
                .max(Duration::from_millis(1));
            self.inner.set_read_timeout(Some(remaining))?;
        }
        self.inner.read(buf)
    }
}

impl Write for TcpControlStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl ControlStream for TcpControlStream {
    fn set_read_deadline(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        self.read_deadline = deadline;
        let timeout = deadline.map(|d| {
            d.saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        self.inner.set_read_timeout(timeout)
    }

    fn close(&mut self) -> io::Result<()> {
        let _ = self.inner.shutdown(Shutdown::Both);
        Ok(())
    }
}

/// TLS 1.3 control stream backed by `rustls::StreamOwned` enforcing true
/// absolute read deadlines.
pub struct TlsControlStream {
    inner: StreamOwned<ClientConnection, TcpStream>,
    read_deadline: Option<Instant>,
}

impl TlsControlStream {
    pub fn new(inner: StreamOwned<ClientConnection, TcpStream>) -> Self {
        Self {
            inner,
            read_deadline: None,
        }
    }
}

impl Read for TlsControlStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.read_deadline {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "i/o timeout"));
            }
            let remaining = deadline
                .saturating_duration_since(now)
                .max(Duration::from_millis(1));
            self.inner.get_mut().set_read_timeout(Some(remaining))?;
        }
        self.inner.read(buf)
    }
}

impl Write for TlsControlStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl ControlStream for TlsControlStream {
    fn set_read_deadline(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        self.read_deadline = deadline;
        let timeout = deadline.map(|d| {
            d.saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        });
        self.inner.get_mut().set_read_timeout(timeout)
    }

    fn close(&mut self) -> io::Result<()> {
        let _ = self.inner.get_mut().shutdown(Shutdown::Both);
        Ok(())
    }
}

/// Reports cleanup failures to stderr, matching `reportE2ECleanupError`.
pub fn report_e2e_cleanup_error(action: &str, err: io::Result<()>) {
    if let Err(e) = err {
        eprintln!("e2e: cleanup {action}: {e}");
    }
}

/// Clears the read deadline on `conn` and reports any error to stderr.
pub fn clear_e2e_read_deadline(conn: &mut dyn ControlStream) {
    report_e2e_cleanup_error("clear read deadline failed", conn.set_read_deadline(None));
}

struct SizedIo<'a>(&'a mut dyn ControlStream);

impl Read for SizedIo<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for SizedIo<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Encodes and writes one `noxa-netproto` message frame.
pub fn write_msg<T: WireEncode>(
    conn: &mut dyn ControlStream,
    mt: MessageType,
    msg: &T,
) -> Result<(), String> {
    let frame = encode(mt, msg).map_err(|e| e.to_string())?;
    write_frame(&mut SizedIo(conn), &frame).map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())
}

/// Reads one `noxa-netproto` frame synchronously.
pub fn read_frame_sync(conn: &mut dyn ControlStream) -> Result<Frame, String> {
    read_frame(&mut SizedIo(conn)).map_err(|e| e.to_string())
}

/// Writes one raw `noxa-netproto` frame synchronously.
pub fn write_frame_sync(conn: &mut dyn ControlStream, frame: &Frame) -> Result<(), String> {
    write_frame(&mut SizedIo(conn), frame).map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())
}
