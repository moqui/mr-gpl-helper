/*
 * This file is part of mr-gpl-helper.
 *
 * mr-gpl-helper is free software: you can redistribute it and/or modify it under the terms of the GNU General Public
 * License as published by the Free Software Foundation, version 3.
 *
 * mr-gpl-helper is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied
 * warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License along with mr-gpl-helper. If not, see
 * <https://www.gnu.org/licenses/>.
 */

//! The byte link to a radio: a USB serial port at 115,200 baud or the radio's TCP port (4403 by default). A
//! [`Connector`] opens one; the session reconnects through it with backoff when it drops.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// The radio's TCP port when none is given.
pub const DEFAULT_TCP_PORT: u16 = 4403;
/// The serial port's speed.
pub const SERIAL_BAUD: u32 = 115_200;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a write to a TCP radio may block before the link is taken as lost.
pub const TCP_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a serial read wakes to see whether its link was closed.
pub const SERIAL_READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Closes a link from another thread.
pub type Closer = Box<dyn FnOnce() + Send>;

/// An open link: its two halves, and a way to close it from another thread so a blocked read returns.
pub struct Link {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub closer: Option<Closer>,
    /// Whether to send the wake bytes first (a serial radio may be asleep, or mid-frame from a client before us).
    pub wake: bool,
}

/// Opens a link to the radio.
pub trait Connector: Send + Sync {
    fn connect(&self) -> io::Result<Link>;
    /// What it connects to, for the log.
    fn describe(&self) -> String;
}

/// The radio's TCP port.
pub struct TcpConnector {
    host: String,
    port: u16,
}

impl TcpConnector {
    /// `host`, `host:port`, `a.b.c.d:port` or `[v6]:port`; the port defaults to [`DEFAULT_TCP_PORT`].
    pub fn parse(target: &str) -> Result<TcpConnector, String> {
        let target = target.trim();
        if target.is_empty() {
            return Err("no TCP host given".to_string());
        }
        if let Ok(addr) = target.parse::<SocketAddr>() {
            return Ok(TcpConnector {
                host: addr.ip().to_string(),
                port: addr.port(),
            });
        }
        if let Some(inner) = target.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            return Ok(TcpConnector {
                host: inner.to_string(),
                port: DEFAULT_TCP_PORT,
            });
        }
        match target.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => {
                let port: u16 = port
                    .parse()
                    .map_err(|_| "the TCP port is not a number from 1 to 65535")?;
                if port == 0 {
                    return Err("the TCP port is not a number from 1 to 65535".to_string());
                }
                Ok(TcpConnector {
                    host: host.to_string(),
                    port,
                })
            }
            // A bare IPv6 address.
            _ => Ok(TcpConnector {
                host: target.to_string(),
                port: DEFAULT_TCP_PORT,
            }),
        }
    }
}

impl Connector for TcpConnector {
    fn connect(&self) -> io::Result<Link> {
        let addrs: Vec<SocketAddr> = (self.host.as_str(), self.port).to_socket_addrs()?.collect();
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no address for the host");
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                Ok(stream) => return tcp_link(stream),
                Err(err) => last = err,
            }
        }
        Err(last)
    }

    fn describe(&self) -> String {
        if self.host.contains(':') {
            format!("tcp [{}]:{}", self.host, self.port)
        } else {
            format!("tcp {}:{}", self.host, self.port)
        }
    }
}

/// A TCP stream set up for a radio: no Nagle delay, and a write that cannot block for ever on a radio that stopped
/// reading.
pub fn prepare_tcp(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(TCP_WRITE_TIMEOUT))
}

/// A link over a connected TCP stream.
pub fn tcp_link(stream: TcpStream) -> io::Result<Link> {
    prepare_tcp(&stream)?;
    let writer = stream.try_clone()?;
    let closer = stream.try_clone()?;
    Ok(Link {
        reader: Box::new(stream),
        writer: Box::new(writer),
        closer: Some(Box::new(move || {
            let _ = closer.shutdown(Shutdown::Both);
        })),
        wake: false,
    })
}

/// A USB serial port.
pub struct SerialConnector {
    path: String,
}

impl SerialConnector {
    pub fn new(path: &str) -> SerialConnector {
        SerialConnector { path: path.to_string() }
    }
}

impl Connector for SerialConnector {
    fn connect(&self) -> io::Result<Link> {
        // The read timeout wakes the reader now and then to see whether the link was closed; a timeout is not an
        // error (see [`read_some`]). The port is opened exclusive, so the reader must end and drop its handle before
        // a reconnect can open it again: closing the link sets the stop flag it checks (`stoppable`).
        let port = serialport::new(&self.path, SERIAL_BAUD)
            .timeout(SERIAL_READ_TIMEOUT)
            .open()
            .map_err(io::Error::other)?;
        let writer = port.try_clone().map_err(io::Error::other)?;
        let (reader, closer) = stoppable(port);
        Ok(Link {
            reader,
            writer: Box::new(writer),
            closer: Some(closer),
            wake: true,
        })
    }

    fn describe(&self) -> String {
        format!("serial {}", self.path)
    }
}

/// A reader that reads as ended once its closer runs: for a link with no shutdown of its own (a serial port), whose
/// reads time out now and then so the stop is seen within one timeout.
pub fn stoppable<R: Read + Send + 'static>(reader: R) -> (Box<dyn Read + Send>, Closer) {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let closer: Closer = Box::new(move || flag.store(true, Ordering::SeqCst));
    (Box::new(StopReader { inner: reader, stop }), closer)
}

struct StopReader<R> {
    inner: R,
    stop: Arc<AtomicBool>,
}

impl<R: Read> Read for StopReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.stop.load(Ordering::SeqCst) {
            return Ok(0);
        }
        self.inner.read(buf)
    }
}

/// One read: `Ok(None)` for a timeout or an interruption (read again), `Ok(Some(0))` at the end.
pub fn read_some(reader: &mut dyn Read, buf: &mut [u8]) -> io::Result<Option<usize>> {
    match reader.read(buf) {
        Ok(len) => Ok(Some(len)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tcp_targets() {
        let parse = |text: &str| TcpConnector::parse(text).map(|c| c.describe());
        assert_eq!(parse("radio.local").unwrap(), "tcp radio.local:4403");
        assert_eq!(parse("192.168.1.9:4000").unwrap(), "tcp 192.168.1.9:4000");
        assert_eq!(parse("[::1]:4403").unwrap(), "tcp [::1]:4403");
        assert_eq!(parse("[fe80::1]").unwrap(), "tcp [fe80::1]:4403");
        assert_eq!(parse("fe80::1").unwrap(), "tcp [fe80::1]:4403");
        assert!(parse("host:notaport").is_err());
        assert!(parse("host:0").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn tcp_writes_time_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        prepare_tcp(&stream).unwrap();
        assert_eq!(stream.write_timeout().unwrap(), Some(TCP_WRITE_TIMEOUT));
        assert!(stream.nodelay().unwrap());
    }

    #[test]
    fn a_stopped_reader_reads_as_ended() {
        let (mut reader, closer) = stoppable(io::repeat(7));
        let mut buf = [0u8; 4];
        assert_eq!(reader.read(&mut buf).unwrap(), 4);
        closer();
        assert_eq!(reader.read(&mut buf).unwrap(), 0);
    }
}
