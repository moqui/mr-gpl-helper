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
use std::time::Duration;

/// The radio's TCP port when none is given.
pub const DEFAULT_TCP_PORT: u16 = 4403;
/// The serial port's speed.
pub const SERIAL_BAUD: u32 = 115_200;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// An open link: its two halves, and a way to close it from another thread so a blocked read returns.
pub struct Link {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub closer: Option<Box<dyn FnOnce() + Send>>,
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

/// A link over a connected TCP stream.
pub fn tcp_link(stream: TcpStream) -> io::Result<Link> {
    stream.set_nodelay(true)?;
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
        // The read timeout only wakes the reader now and then; a timeout is not an error (see [`read_some`]).
        let port = serialport::new(&self.path, SERIAL_BAUD)
            .timeout(Duration::from_millis(500))
            .open()
            .map_err(io::Error::other)?;
        let writer = port.try_clone().map_err(io::Error::other)?;
        Ok(Link {
            reader: Box::new(port),
            writer: Box::new(writer),
            closer: None,
            wake: true,
        })
    }

    fn describe(&self) -> String {
        format!("serial {}", self.path)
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
}
