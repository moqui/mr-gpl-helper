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

//! A fake radio running Meshtastic's client API, for the tests (feature `fake`): framed protobufs over TCP, or over a
//! socket pair as a serial port would carry them (wake bytes first). It answers the handshake with a scripted node
//! database, channels (with keys, so a test can check they never reach mr-moqui) and configuration, records what
//! the helper sends, answers each packet with a queue status and a want_ack direct message as its [`AckMode`] says,
//! and lets a test inject packets and drop the link.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use meshtastic::protobufs as pb;
use prost::Message;

use super::framing;
use super::link::{self, Connector, Link};
use super::radio::BROADCAST;

/// How the fake answers a direct message that wants an acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckMode {
    /// The recipient acknowledges.
    Ack,
    /// Our radio gives up with this reason.
    Nak(pb::routing::Error),
    /// Our radio hears a neighbour pass it on, and nothing more.
    Implicit,
    /// The implicit acknowledgement, then the recipient's.
    ImplicitThenAck,
    /// No answer at all.
    Silent,
}

/// What the fake radio is.
#[derive(Clone, Debug)]
pub struct FakeConfig {
    pub my_num: u32,
    pub long_name: String,
    pub short_name: String,
    pub public_key: Vec<u8>,
    /// Sent in the security configuration as a real radio does; it must never reach mr-moqui or the log.
    pub private_key: Vec<u8>,
    pub firmware: String,
    /// Other nodes in its database.
    pub nodes: Vec<pb::NodeInfo>,
    /// Its channels, keys included.
    pub channels: Vec<pb::Channel>,
    pub ack: AckMode,
    /// Whether it answers each packet with a queue status (firmware since 1.3 does).
    pub queue_status: bool,
}

/// Bytes that look like nothing real: `seed` repeated with a counter, 32 of them.
pub fn test_key(seed: u8) -> Vec<u8> {
    (0..32u8)
        .map(|index| seed.wrapping_add(index.wrapping_mul(7)))
        .collect()
}

impl FakeConfig {
    /// A radio `!0a0b0c0d` with two other nodes (one with a public key, one without) and two channels.
    pub fn standard() -> FakeConfig {
        let node = |num: u32, long: &str, short: &str, key: Vec<u8>, last_heard: u32| pb::NodeInfo {
            num,
            user: Some(pb::User {
                id: format!("!{num:08x}"),
                long_name: long.to_string(),
                short_name: short.to_string(),
                public_key: key,
                ..pb::User::default()
            }),
            last_heard,
            snr: 6.25,
            hops_away: Some(1),
            position: Some(pb::Position {
                latitude_i: Some(405_000_000),
                longitude_i: Some(-1_110_000_000),
                altitude: Some(1400),
                time: 1_700_000_000,
                precision_bits: 13,
                ..pb::Position::default()
            }),
            ..pb::NodeInfo::default()
        };
        let channel = |index: i32, name: &str, role: pb::channel::Role, psk: Vec<u8>| pb::Channel {
            index,
            role: role as i32,
            settings: Some(pb::ChannelSettings {
                name: name.to_string(),
                psk,
                ..pb::ChannelSettings::default()
            }),
        };
        FakeConfig {
            my_num: 0x0a0b_0c0d,
            long_name: "Site Hub".to_string(),
            short_name: "HUB".to_string(),
            public_key: test_key(0x10),
            private_key: test_key(0xA0),
            firmware: "2.8.3.65961e2".to_string(),
            nodes: vec![
                node(0x1111_2222, "Alice Handheld", "ALC", test_key(0x30), 1_700_000_100),
                node(0x3333_4444, "Old Repeater", "RPT", Vec::new(), 1_700_000_050),
            ],
            channels: vec![
                // The primary's name is empty, so it shows as its preset's, "LongFast".
                channel(0, "", pb::channel::Role::Primary, vec![1]),
                channel(1, "Ops", pb::channel::Role::Secondary, test_key(0xC0)),
                channel(2, "", pb::channel::Role::Disabled, Vec::new()),
            ],
            ack: AckMode::Ack,
            queue_status: true,
        }
    }
}

type Closer = Box<dyn FnOnce() + Send>;

struct Shared {
    config: FakeConfig,
    writer: Option<Box<dyn Write + Send>>,
    closer: Option<Closer>,
    received: Vec<pb::ToRadio>,
    handshakes: usize,
    connections: usize,
    /// Takes everything and answers nothing, as a hung radio would.
    mute: bool,
}

/// A fake radio; clones share it.
#[derive(Clone)]
pub struct FakeRadio {
    shared: Arc<Mutex<Shared>>,
}

impl FakeRadio {
    pub fn new(config: FakeConfig) -> FakeRadio {
        FakeRadio {
            shared: Arc::new(Mutex::new(Shared {
                config,
                writer: None,
                closer: None,
                received: Vec::new(),
                handshakes: 0,
                connections: 0,
                mute: false,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Listens on a local TCP port, as a radio's Wi-Fi does; each new client takes the radio from the last.
    pub fn listen_tcp(&self) -> io::Result<SocketAddr> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let radio = self.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else {
                    continue;
                };
                if let Err(err) = radio.serve_tcp(stream) {
                    eprintln!("fake radio: {err}");
                }
            }
        });
        Ok(addr)
    }

    fn serve_tcp(&self, stream: TcpStream) -> io::Result<()> {
        let writer = stream.try_clone()?;
        let closer = stream.try_clone()?;
        self.serve(
            Box::new(stream),
            Box::new(writer),
            Box::new(move || {
                let _ = closer.shutdown(Shutdown::Both);
            }),
        );
        Ok(())
    }

    /// A connector that opens a socket pair to this radio, serial-style (the helper sends wake bytes first).
    #[cfg(unix)]
    pub fn serial_connector(&self) -> Arc<dyn Connector> {
        Arc::new(PairConnector { radio: self.clone() })
    }

    /// A connector that behaves as a serial port does: opened exclusive (a connect fails while any handle of the
    /// last link is still open), no shutdown of its own, reads that time out now and then. The helper must stop its
    /// reader by the link's closer and drop both halves before it can connect again.
    #[cfg(unix)]
    pub fn exclusive_connector(&self) -> Arc<dyn Connector> {
        Arc::new(ExclusiveConnector {
            radio: self.clone(),
            open: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn serve(&self, reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send>, closer: Closer) {
        {
            let mut shared = self.lock();
            if let Some(old) = shared.closer.take() {
                old();
            }
            shared.writer = Some(writer);
            shared.closer = Some(closer);
            shared.connections += 1;
        }
        let radio = self.clone();
        thread::spawn(move || radio.read_loop(reader));
    }

    fn read_loop(&self, mut reader: Box<dyn Read + Send>) {
        let mut decoder = framing::Decoder::new();
        let mut buf = [0u8; 1024];
        loop {
            let len = match link::read_some(&mut *reader, &mut buf) {
                Ok(None) => continue,
                Ok(Some(0)) | Err(_) => return,
                Ok(Some(len)) => len,
            };
            for frame in decoder.feed(&buf[..len]) {
                if let Ok(msg) = pb::ToRadio::decode(frame.as_slice()) {
                    self.handle(msg);
                }
            }
        }
    }

    fn handle(&self, msg: pb::ToRadio) {
        use pb::to_radio::PayloadVariant as T;
        let mut shared = self.lock();
        shared.received.push(msg.clone());
        if shared.mute {
            return;
        }
        match msg.payload_variant {
            Some(T::WantConfigId(nonce)) => {
                shared.handshakes += 1;
                let replies = handshake(&shared.config, nonce);
                send_all(&mut shared, &replies);
            }
            Some(T::Packet(packet)) => {
                let mut replies = Vec::new();
                if shared.config.queue_status {
                    replies.push(queue_status(packet.id));
                }
                replies.extend(acks(&shared.config, &packet));
                send_all(&mut shared, &replies);
            }
            Some(T::Heartbeat(_)) => {
                send_all(&mut shared, &[queue_status(0)]);
            }
            _ => {}
        }
    }

    /// Sends `msg` to the connected helper; false when none is connected.
    pub fn inject(&self, msg: pb::FromRadio) -> bool {
        let mut shared = self.lock();
        send_all(&mut shared, &[msg])
    }

    /// A packet heard from the mesh.
    pub fn inject_packet(&self, packet: pb::MeshPacket) -> bool {
        self.inject(pb::FromRadio {
            payload_variant: Some(pb::from_radio::PayloadVariant::Packet(packet)),
            ..pb::FromRadio::default()
        })
    }

    /// Raw bytes to the helper, framed or not (debug text, corrupt headers).
    pub fn inject_bytes(&self, bytes: &[u8]) -> bool {
        let mut shared = self.lock();
        match shared.writer.as_mut() {
            Some(writer) => writer.write_all(bytes).and_then(|()| writer.flush()).is_ok(),
            None => false,
        }
    }

    /// Drops the connected link, as a radio unplugged or rebooted would.
    pub fn drop_link(&self) {
        let mut shared = self.lock();
        shared.writer = None;
        if let Some(closer) = shared.closer.take() {
            closer();
        }
    }

    /// A radio that stops answering, its link still open.
    pub fn set_mute(&self, mute: bool) {
        self.lock().mute = mute;
    }

    /// What the radio is from its next handshake on: another radio on the same port, or this one reset.
    pub fn set_config(&self, config: FakeConfig) {
        self.lock().config = config;
    }

    pub fn set_ack(&self, ack: AckMode) {
        self.lock().config.ack = ack;
    }

    /// The packets the helper sent.
    pub fn packets(&self) -> Vec<pb::MeshPacket> {
        self.lock()
            .received
            .iter()
            .filter_map(|msg| match &msg.payload_variant {
                Some(pb::to_radio::PayloadVariant::Packet(packet)) => Some(packet.clone()),
                _ => None,
            })
            .collect()
    }

    /// Everything the helper sent.
    pub fn received(&self) -> Vec<pb::ToRadio> {
        self.lock().received.clone()
    }

    pub fn handshakes(&self) -> usize {
        self.lock().handshakes
    }

    pub fn connections(&self) -> usize {
        self.lock().connections
    }

    pub fn config(&self) -> FakeConfig {
        self.lock().config.clone()
    }
}

fn send_all(shared: &mut Shared, msgs: &[pb::FromRadio]) -> bool {
    let Some(writer) = shared.writer.as_mut() else {
        return false;
    };
    for msg in msgs {
        let Some(frame) = framing::encode(&msg.encode_to_vec()) else {
            continue;
        };
        if writer.write_all(&frame).and_then(|()| writer.flush()).is_err() {
            return false;
        }
    }
    true
}

fn from_radio(variant: pb::from_radio::PayloadVariant) -> pb::FromRadio {
    pb::FromRadio {
        id: 0,
        payload_variant: Some(variant),
    }
}

fn queue_status(mesh_packet_id: u32) -> pb::FromRadio {
    from_radio(pb::from_radio::PayloadVariant::QueueStatus(pb::QueueStatus {
        res: 0,
        free: 15,
        maxlen: 16,
        mesh_packet_id,
    }))
}

/// What the firmware sends for `want_config_id`, in its order (PhoneAPI's states).
fn handshake(config: &FakeConfig, nonce: u32) -> Vec<pb::FromRadio> {
    use pb::from_radio::PayloadVariant as V;
    let mut msgs = vec![
        from_radio(V::MyInfo(pb::MyNodeInfo {
            my_node_num: config.my_num,
            ..pb::MyNodeInfo::default()
        })),
        from_radio(V::NodeInfo(pb::NodeInfo {
            num: config.my_num,
            user: Some(pb::User {
                id: format!("!{:08x}", config.my_num),
                long_name: config.long_name.clone(),
                short_name: config.short_name.clone(),
                public_key: config.public_key.clone(),
                ..pb::User::default()
            }),
            device_metrics: Some(pb::DeviceMetrics {
                battery_level: Some(101),
                voltage: Some(4.2),
                channel_utilization: Some(12.5),
                air_util_tx: Some(1.5),
                uptime_seconds: Some(3600),
            }),
            ..pb::NodeInfo::default()
        })),
        from_radio(V::Metadata(pb::DeviceMetadata {
            firmware_version: config.firmware.clone(),
            has_pkc: true,
            ..pb::DeviceMetadata::default()
        })),
    ];
    for channel in &config.channels {
        msgs.push(from_radio(V::Channel(channel.clone())));
    }
    msgs.push(from_radio(V::Config(pb::Config {
        payload_variant: Some(pb::config::PayloadVariant::Lora(pb::config::LoRaConfig {
            use_preset: true,
            modem_preset: pb::config::lo_ra_config::ModemPreset::LongFast as i32,
            region: pb::config::lo_ra_config::RegionCode::Us as i32,
            hop_limit: 3,
            tx_enabled: true,
            ..pb::config::LoRaConfig::default()
        })),
    })));
    msgs.push(from_radio(V::Config(pb::Config {
        payload_variant: Some(pb::config::PayloadVariant::Security(pb::config::SecurityConfig {
            public_key: config.public_key.clone(),
            private_key: config.private_key.clone(),
            ..pb::config::SecurityConfig::default()
        })),
    })));
    for node in &config.nodes {
        msgs.push(from_radio(V::NodeInfo(node.clone())));
    }
    msgs.push(from_radio(V::ConfigCompleteId(nonce)));
    msgs
}

/// A routing packet about `request_id`, from `from` to our radio.
pub fn routing_packet(my_num: u32, from: u32, request_id: u32, error: pb::routing::Error) -> pb::FromRadio {
    let routing = pb::Routing {
        variant: Some(pb::routing::Variant::ErrorReason(error as i32)),
    };
    from_radio(pb::from_radio::PayloadVariant::Packet(pb::MeshPacket {
        from,
        to: my_num,
        id: request_id.wrapping_add(0x1000),
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::RoutingApp as i32,
            payload: routing.encode_to_vec(),
            request_id,
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    }))
}

fn acks(config: &FakeConfig, packet: &pb::MeshPacket) -> Vec<pb::FromRadio> {
    let is_text = matches!(
        &packet.payload_variant,
        Some(pb::mesh_packet::PayloadVariant::Decoded(data)) if data.portnum == pb::PortNum::TextMessageApp as i32
    );
    if !is_text || !packet.want_ack || packet.to == BROADCAST {
        return Vec::new();
    }
    let me = config.my_num;
    let none = pb::routing::Error::None;
    match config.ack {
        AckMode::Ack => vec![routing_packet(me, packet.to, packet.id, none)],
        AckMode::Nak(error) => vec![routing_packet(me, me, packet.id, error)],
        AckMode::Implicit => vec![routing_packet(me, me, packet.id, none)],
        AckMode::ImplicitThenAck => vec![
            routing_packet(me, me, packet.id, none),
            routing_packet(me, packet.to, packet.id, none),
        ],
        AckMode::Silent => Vec::new(),
    }
}

/// A text packet heard from `from`: to us (direct) or broadcast on `channel`.
pub fn text_from(from: u32, to: u32, channel: u32, text: &str) -> pb::MeshPacket {
    pb::MeshPacket {
        from,
        to,
        channel,
        id: 0x5151_0000 ^ from,
        rx_time: 1_700_000_200,
        rx_snr: 7.5,
        rx_rssi: -90,
        hop_limit: 2,
        hop_start: 3,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::TextMessageApp as i32,
            payload: text.as_bytes().to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    }
}

/// A socket pair per connection, the far end served by the fake.
#[cfg(unix)]
struct PairConnector {
    radio: FakeRadio,
}

#[cfg(unix)]
impl Connector for PairConnector {
    fn connect(&self) -> io::Result<Link> {
        use std::os::unix::net::UnixStream;
        let (ours, theirs) = UnixStream::pair()?;
        let their_writer = theirs.try_clone()?;
        let their_closer = theirs.try_clone()?;
        self.radio.serve(
            Box::new(theirs),
            Box::new(their_writer),
            Box::new(move || {
                let _ = their_closer.shutdown(Shutdown::Both);
            }),
        );
        let writer = ours.try_clone()?;
        let closer = ours.try_clone()?;
        Ok(Link {
            reader: Box::new(ours),
            writer: Box::new(writer),
            closer: Some(Box::new(move || {
                let _ = closer.shutdown(Shutdown::Both);
            })),
            wake: true,
        })
    }

    fn describe(&self) -> String {
        "fake serial".to_string()
    }
}

/// A serial-style port: exclusive, no shutdown, timed reads.
#[cfg(unix)]
struct ExclusiveConnector {
    radio: FakeRadio,
    /// The helper's handles of the current link still open.
    open: Arc<AtomicUsize>,
}

#[cfg(unix)]
impl Connector for ExclusiveConnector {
    fn connect(&self) -> io::Result<Link> {
        use std::os::unix::net::UnixStream;
        if self.open.load(Ordering::SeqCst) > 0 {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, "the port is busy"));
        }
        let (ours, theirs) = UnixStream::pair()?;
        ours.set_read_timeout(Some(Duration::from_millis(50)))?;
        let their_writer = theirs.try_clone()?;
        let their_closer = theirs.try_clone()?;
        self.radio.serve(
            Box::new(theirs),
            Box::new(their_writer),
            Box::new(move || {
                let _ = their_closer.shutdown(Shutdown::Both);
            }),
        );
        let writer = Counted::new(ours.try_clone()?, &self.open);
        let (reader, closer) = link::stoppable(Counted::new(ours, &self.open));
        Ok(Link {
            reader,
            writer: Box::new(writer),
            closer: Some(closer),
            wake: true,
        })
    }

    fn describe(&self) -> String {
        "fake exclusive serial".to_string()
    }
}

/// A handle counted while it is open.
#[cfg(unix)]
struct Counted<T> {
    inner: T,
    open: Arc<AtomicUsize>,
}

#[cfg(unix)]
impl<T> Counted<T> {
    fn new(inner: T, open: &Arc<AtomicUsize>) -> Counted<T> {
        open.fetch_add(1, Ordering::SeqCst);
        Counted {
            inner,
            open: open.clone(),
        }
    }
}

#[cfg(unix)]
impl<T> Drop for Counted<T> {
    fn drop(&mut self) {
        self.open.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(unix)]
impl<T: Read> Read for Counted<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

#[cfg(unix)]
impl<T: Write> Write for Counted<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
