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

//! What the helper knows of the radio, and the translation between the client API's protobufs and the helper
//! protocol's lines, with no I/O: [`Radio::apply`] takes a `FromRadio` and gives what it means, and the packet
//! builders give the `ToRadio`s the session writes.
//!
//! Every value from the radio is untrusted: names are cut to the protocol's limits, numbers checked finite and in
//! range, so the helper never writes a line mr-moqui would refuse. Secrets the radio sends during the handshake (a
//! channel's key, the radio's private key) are zeroed and dropped here and never kept.

use std::collections::{BTreeMap, HashMap};

use meshtastic::protobufs as pb;
use moqui_mesh::helper::proto;
use prost::Message;
use zeroize::Zeroize;

use crate::log::cut;
use crate::{debug, warn};

/// The broadcast node number.
pub const BROADCAST: u32 = u32::MAX;
/// The most bytes of text the helper sends in one message, direct or on a channel: what the stock apps allow. The
/// firmware's own bound is higher (233 bytes of payload, less with PKC; docs/meshtastic-facts.md, limits).
pub const TEXT_MAX: usize = 200;
/// The most sends wanting an acknowledgement the helper keeps open at once.
pub const IN_FLIGHT: usize = 8;
/// The hop limit when the radio's configuration says none (the firmware's default, `HOP_RELIABLE`).
pub const DEFAULT_HOP_LIMIT: u32 = 3;
/// The most nodes kept; past it the one heard longest ago goes.
pub const MAX_NODES: usize = 4096;
/// The network's name on the line.
pub const NETWORK: &str = "meshtastic";

/// A node number in its text form, `!` and eight lowercase hex digits.
pub fn address(num: u32) -> String {
    format!("!{num:08x}")
}

/// A node number from its text form (`!a1b2c3d4`, either case).
pub fn parse_address(text: &str) -> Option<u32> {
    let hex = text.strip_prefix('!')?;
    if hex.len() != 8 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// Lowercase hex of a 32-byte public key; any other length is no key.
pub fn key_hex(key: &[u8]) -> Option<String> {
    if key.len() != 32 {
        return None;
    }
    Some(key.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// A node the radio knows.
#[derive(Clone, Debug, Default)]
pub struct Node {
    pub num: u32,
    pub long_name: String,
    pub short_name: String,
    pub public_key: Option<Vec<u8>>,
    pub role: Option<String>,
    pub last_heard: Option<u64>,
    pub hops: Option<u8>,
    pub snr: Option<f32>,
    pub position: Option<proto::Position>,
    pub metrics: Option<proto::Metrics>,
}

impl Node {
    fn contact(&self) -> proto::Contact {
        proto::Contact {
            address: address(self.num),
            name: self.long_name.clone(),
            short_name: non_empty(&self.short_name),
            public_key: self.public_key.as_deref().and_then(key_hex),
            role: self.role.clone(),
            last_heard: self.last_heard,
            hops: self.hops,
            snr: self.snr,
            position: self.position.clone(),
        }
    }

    /// Names and role from a `User`; its key only when `key` says it comes from the radio's own node list. A
    /// `User` heard over the mesh is unauthenticated: anyone can send one for any node number, so its key is never
    /// taken (it would show in a `node` event and pin our direct messages to the wrong key).
    fn set_user(&mut self, user: &pb::User, key: KeySource) {
        self.long_name = name(&user.long_name);
        self.short_name = short_name(&user.short_name);
        if key == KeySource::RadioNodeList && user.public_key.len() == 32 {
            self.public_key = Some(user.public_key.clone());
        }
        self.role = pb::config::device_config::Role::try_from(user.role)
            .ok()
            .map(|role| role.as_str_name().to_ascii_lowercase());
    }
}

/// Zeroes the secrets a `FromRadio` can carry: a channel's PSK, the radio's private key, the Wi-Fi and MQTT
/// passwords. Every message is scrubbed before it is used or dropped, whether the session reads it or not. Best
/// effort: it reaches the decoded message, not what an allocator held before.
pub fn scrub(msg: &mut pb::FromRadio) {
    use pb::from_radio::PayloadVariant as V;
    match msg.payload_variant.as_mut() {
        Some(V::Channel(channel)) => {
            if let Some(settings) = channel.settings.as_mut() {
                settings.psk.zeroize();
            }
        }
        Some(V::Config(config)) => match config.payload_variant.as_mut() {
            Some(pb::config::PayloadVariant::Security(security)) => security.private_key.zeroize(),
            Some(pb::config::PayloadVariant::Network(network)) => network.wifi_psk.zeroize(),
            _ => {}
        },
        Some(V::ModuleConfig(module)) => {
            if let Some(pb::module_config::PayloadVariant::Mqtt(mqtt)) = module.payload_variant.as_mut() {
                mqtt.password.zeroize();
            }
        }
        _ => {}
    }
}

/// Where a `User` came from, which decides whether its key is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeySource {
    /// The radio's own node list (`FromRadio.node_info`): the keys it encrypts and decrypts with.
    RadioNodeList,
    /// A node info packet heard over the mesh: unauthenticated.
    Mesh,
}

/// A channel: never its key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelInfo {
    pub name: String,
    pub role: pb::channel::Role,
}

/// What a `FromRadio` means to the session.
#[derive(Debug)]
pub enum Effect {
    /// An event for mr-moqui.
    Event(proto::FromHelper),
    /// The handshake with this nonce is done.
    ConfigComplete(u32),
    /// The radio's transmit queue, and the outcome of the packet `mesh_packet_id` when it is not 0.
    Queue { res: i32, free: u32, mesh_packet_id: u32 },
    /// A routing answer about one of our packets: an acknowledgement (`error` 0) or not.
    Routing { request_id: u32, from: u32, error: i32 },
    /// The radio restarted; the handshake starts again.
    Rebooted,
}

/// The radio as the handshake and the traffic since describe it.
#[derive(Debug)]
pub struct Radio {
    pub my_num: Option<u32>,
    /// From the security configuration, used when our own node's record has no key.
    own_key: Option<Vec<u8>>,
    pub nodes: HashMap<u32, Node>,
    pub channels: BTreeMap<u32, ChannelInfo>,
    pub firmware: Option<String>,
    pub region: Option<String>,
    /// The modem preset's name (`LONG_FAST`), or `CUSTOM`.
    pub preset: Option<String>,
    pub hop_limit: u32,
    /// Whether the firmware says it does PKC (2.5 and later).
    pub has_pkc: Option<bool>,
}

impl Default for Radio {
    fn default() -> Radio {
        Radio {
            my_num: None,
            own_key: None,
            nodes: HashMap::new(),
            channels: BTreeMap::new(),
            firmware: None,
            region: None,
            preset: None,
            hop_limit: DEFAULT_HOP_LIMIT,
            has_pkc: None,
        }
    }
}

impl Radio {
    /// What `msg` means; `ready` once the handshake is done (before it, nodes are the radio's list, not news).
    pub fn apply(&mut self, mut msg: pb::FromRadio, ready: bool, now: u64) -> Vec<Effect> {
        use pb::from_radio::PayloadVariant as V;
        scrub(&mut msg);
        let Some(variant) = msg.payload_variant else {
            return Vec::new();
        };
        match variant {
            V::Packet(packet) => self.packet(packet, ready, now),
            V::MyInfo(info) => {
                self.my_num = Some(info.my_node_num);
                Vec::new()
            }
            V::NodeInfo(info) => {
                let contact = self.node_info(&info);
                if ready && Some(info.num) != self.my_num {
                    vec![Effect::Event(proto::FromHelper::Node(contact))]
                } else {
                    Vec::new()
                }
            }
            V::Config(config) => {
                self.config(config);
                Vec::new()
            }
            V::Channel(channel) => {
                self.channel(&channel);
                Vec::new()
            }
            V::Metadata(metadata) => {
                self.firmware = non_empty(&name(&metadata.firmware_version));
                self.has_pkc = Some(metadata.has_pkc);
                Vec::new()
            }
            V::ConfigCompleteId(nonce) => vec![Effect::ConfigComplete(nonce)],
            V::Rebooted(_) => vec![Effect::Rebooted],
            V::QueueStatus(queue) => vec![Effect::Queue {
                res: queue.res,
                free: queue.free,
                mesh_packet_id: queue.mesh_packet_id,
            }],
            V::ClientNotification(note) => {
                // A notice from the firmware for its user (a duplicated key, a low-entropy key): logged cut, since it
                // is about the radio's state and holds no key.
                warn!("the radio says: {}", cut(&note.message, 160));
                Vec::new()
            }
            // Its debug log, module settings (the MQTT password scrubbed), files, MQTT proxying and the rest are not
            // ours to carry.
            _ => Vec::new(),
        }
    }

    fn config(&mut self, config: pb::Config) {
        use pb::config::PayloadVariant as C;
        match config.payload_variant {
            Some(C::Lora(lora)) => {
                self.region = pb::config::lo_ra_config::RegionCode::try_from(lora.region)
                    .ok()
                    .map(|region| region.as_str_name().to_string());
                self.preset = if lora.use_preset {
                    pb::config::lo_ra_config::ModemPreset::try_from(lora.modem_preset)
                        .ok()
                        .map(|preset| preset.as_str_name().to_string())
                } else {
                    Some("CUSTOM".to_string())
                };
                self.hop_limit = match lora.hop_limit {
                    0 => DEFAULT_HOP_LIMIT,
                    limit => limit.min(7),
                };
            }
            // Its private key was scrubbed already; only the public key is kept.
            Some(C::Security(security)) if security.public_key.len() == 32 => {
                self.own_key = Some(security.public_key);
            }
            _ => {}
        }
    }

    fn channel(&mut self, channel: &pb::Channel) {
        let Ok(index) = u32::try_from(channel.index) else {
            return;
        };
        if index >= proto::MAX_CHANNELS as u32 {
            return;
        }
        let role = pb::channel::Role::try_from(channel.role).unwrap_or(pb::channel::Role::Disabled);
        if role == pb::channel::Role::Disabled {
            self.channels.remove(&index);
            return;
        }
        let channel_name = channel
            .settings
            .as_ref()
            .map_or(String::new(), |settings| name(&settings.name));
        self.channels.insert(
            index,
            ChannelInfo {
                name: channel_name,
                role,
            },
        );
    }

    fn node_info(&mut self, info: &pb::NodeInfo) -> proto::Contact {
        self.make_room(info.num);
        let node = self.nodes.entry(info.num).or_insert_with(|| Node {
            num: info.num,
            ..Node::default()
        });
        if let Some(user) = info.user.as_ref() {
            node.set_user(user, KeySource::RadioNodeList);
        }
        if let Some(position) = info.position.as_ref().and_then(position) {
            node.position = Some(position);
        }
        if info.last_heard != 0 {
            node.last_heard = Some(u64::from(info.last_heard));
        }
        if info.snr.is_finite() && info.snr != 0.0 {
            node.snr = Some(info.snr);
        }
        if let Some(hops) = info.hops_away {
            node.hops = u8::try_from(hops).ok();
        }
        if let Some(metrics) = info.device_metrics.as_ref() {
            node.metrics = Some(metrics_of(metrics, None));
        }
        node.contact()
    }

    /// Before a new node goes in at the limit, the one heard longest ago (never ours) goes out.
    fn make_room(&mut self, num: u32) {
        if self.nodes.len() < MAX_NODES || self.nodes.contains_key(&num) {
            return;
        }
        let oldest = self
            .nodes
            .values()
            .filter(|node| Some(node.num) != self.my_num)
            .min_by_key(|node| node.last_heard.unwrap_or(0))
            .map(|node| node.num);
        if let Some(oldest) = oldest {
            self.nodes.remove(&oldest);
        }
    }

    fn heard(&mut self, packet: &pb::MeshPacket, now: u64) {
        if packet.from == 0 || packet.from == BROADCAST {
            return;
        }
        self.make_room(packet.from);
        let node = self.nodes.entry(packet.from).or_insert_with(|| Node {
            num: packet.from,
            ..Node::default()
        });
        node.last_heard = Some(if packet.rx_time != 0 {
            u64::from(packet.rx_time)
        } else {
            now
        });
        if packet.rx_snr.is_finite() && packet.rx_snr != 0.0 {
            node.snr = Some(packet.rx_snr);
        }
        if let Some(hops) = hops(packet) {
            node.hops = Some(hops);
        }
    }

    fn packet(&mut self, packet: pb::MeshPacket, ready: bool, now: u64) -> Vec<Effect> {
        use pb::mesh_packet::PayloadVariant as P;
        let Some(P::Decoded(data)) = packet.payload_variant.as_ref() else {
            // A packet the radio could not decrypt either: nothing in it is ours.
            debug!("packet {:#010x} from {} not decoded", packet.id, address(packet.from));
            return Vec::new();
        };
        let ours = Some(packet.from) == self.my_num;
        let port = pb::PortNum::try_from(data.portnum).unwrap_or(pb::PortNum::UnknownApp);
        if port == pb::PortNum::RoutingApp {
            // Our own radio's routing answers (implicit acknowledgements, NAKs it made) come from our own number.
            return match pb::Routing::decode(data.payload.as_slice()) {
                Ok(routing) => match routing.variant {
                    Some(pb::routing::Variant::ErrorReason(error)) if data.request_id != 0 => vec![Effect::Routing {
                        request_id: data.request_id,
                        from: packet.from,
                        error,
                    }],
                    _ => Vec::new(),
                },
                Err(_) => {
                    debug!("a routing packet from {} did not decode", address(packet.from));
                    Vec::new()
                }
            };
        }
        if ours {
            return Vec::new();
        }
        self.heard(&packet, now);
        match port {
            pb::PortNum::TextMessageApp => self.text(&packet, data, ready),
            pb::PortNum::PositionApp => {
                let Ok(decoded) = pb::Position::decode(data.payload.as_slice()) else {
                    debug!("a position from {} did not decode", address(packet.from));
                    return Vec::new();
                };
                let Some(position) = position(&decoded) else {
                    return Vec::new();
                };
                if let Some(node) = self.nodes.get_mut(&packet.from) {
                    node.position = Some(position.clone());
                }
                vec![Effect::Event(proto::FromHelper::Position(proto::PositionReport {
                    from: address(packet.from),
                    position,
                }))]
            }
            pb::PortNum::NodeinfoApp => {
                let Ok(user) = pb::User::decode(data.payload.as_slice()) else {
                    debug!("a node info from {} did not decode", address(packet.from));
                    return Vec::new();
                };
                let Some(node) = self.nodes.get_mut(&packet.from) else {
                    return Vec::new();
                };
                node.set_user(&user, KeySource::Mesh);
                vec![Effect::Event(proto::FromHelper::Node(node.contact()))]
            }
            pb::PortNum::TelemetryApp => {
                let Ok(telemetry) = pb::Telemetry::decode(data.payload.as_slice()) else {
                    debug!("a telemetry packet from {} did not decode", address(packet.from));
                    return Vec::new();
                };
                let Some(pb::telemetry::Variant::DeviceMetrics(device)) = telemetry.variant else {
                    return Vec::new();
                };
                let metrics = metrics_of(&device, Some(address(packet.from)));
                if let Some(node) = self.nodes.get_mut(&packet.from) {
                    node.metrics = Some(proto::Metrics {
                        from: None,
                        ..metrics.clone()
                    });
                }
                vec![Effect::Event(proto::FromHelper::Metrics(metrics))]
            }
            _ => Vec::new(),
        }
    }

    fn text(&mut self, packet: &pb::MeshPacket, data: &pb::Data, ready: bool) -> Vec<Effect> {
        if data.emoji != 0 {
            // A reaction to another message: Mesh carries no reactions (plans/archive/Chat-Mesh.md §1).
            debug!("a reaction from {} passed over", address(packet.from));
            return Vec::new();
        }
        let direct = Some(packet.to) == self.my_num;
        if !direct && packet.to != BROADCAST {
            return Vec::new();
        }
        // PKC only when the radio decrypted it with the sender's key, to our key, and says which key: then the
        // sender is bound to that key (Mesh-Helper.md, `pkc` is the trust mark). A direct message under a channel's
        // key, and any channel message, is not PKC. Nor is one that came through an MQTT gateway: it passed a broker
        // and a node we know nothing of, and the mark is kept for what came over the air.
        if direct && packet.pki_encrypted && packet.via_mqtt {
            debug!(
                "a PKC message from {} came over MQTT; not marked PKC",
                address(packet.from)
            );
        }
        let public_key = if direct && packet.pki_encrypted && !packet.via_mqtt {
            let key = key_hex(&packet.public_key);
            if key.is_none() {
                warn!(
                    "a PKC message {:#010x} from {} came without the sender's key; not marked PKC",
                    packet.id,
                    address(packet.from)
                );
            }
            key
        } else {
            None
        };
        // The key the radio decrypted with is the sender's, so it is ours for the node too; a change is news.
        let mut changed = None;
        if public_key.is_some() {
            if let Some(node) = self.nodes.get_mut(&packet.from) {
                if node.public_key.as_deref() != Some(packet.public_key.as_slice()) {
                    node.public_key = Some(packet.public_key.clone());
                    changed = Some(node.contact());
                }
            }
        }
        let text = String::from_utf8_lossy(&data.payload);
        let message = proto::Message {
            from: address(packet.from),
            channel: (!direct).then_some(proto::ChannelRef::Index(packet.channel)),
            text: cut(&text, proto::MAX_TEXT),
            pkc: public_key.is_some(),
            public_key,
            sent_at: None,
            received_at: (packet.rx_time != 0).then_some(u64::from(packet.rx_time)),
            hops: hops(packet),
            snr: (packet.rx_snr.is_finite() && packet.rx_snr != 0.0).then_some(packet.rx_snr),
            rssi: (packet.rx_rssi != 0).then_some(packet.rx_rssi),
            packet_id: (packet.id != 0).then_some(packet.id),
        };
        if !ready {
            debug!("a message from {} before the handshake ended", address(packet.from));
        }
        let mut effects = vec![Effect::Event(proto::FromHelper::Message(message))];
        if let Some(contact) = changed {
            effects.push(Effect::Event(proto::FromHelper::Node(contact)));
        }
        effects
    }

    /// Our identity, once the radio has said its node number.
    pub fn identity(&self) -> Option<proto::Identity> {
        let num = self.my_num?;
        let node = self.nodes.get(&num);
        let key = node
            .and_then(|node| node.public_key.clone())
            .or_else(|| self.own_key.clone());
        Some(proto::Identity {
            address: address(num),
            name: node.map_or(String::new(), |node| node.long_name.clone()),
            short_name: node.and_then(|node| non_empty(&node.short_name)),
            public_key: key.as_deref().and_then(key_hex),
        })
    }

    /// Every node but ours, heard most recently first.
    pub fn contacts(&self) -> Vec<proto::Contact> {
        let mut nodes: Vec<&Node> = self
            .nodes
            .values()
            .filter(|node| Some(node.num) != self.my_num)
            .collect();
        nodes.sort_by_key(|node| std::cmp::Reverse(node.last_heard.unwrap_or(0)));
        nodes.into_iter().map(Node::contact).collect()
    }

    /// The channels in use: index, name and role, never a key. A primary channel with no name shows its preset's
    /// name, as the apps do (`LongFast`).
    pub fn channel_list(&self) -> Vec<proto::Channel> {
        self.channels
            .iter()
            .map(|(index, info)| proto::Channel {
                index: *index,
                name: self.channel_name(info),
                role: Some(info.role.as_str_name().to_ascii_lowercase()),
            })
            .collect()
    }

    fn channel_name(&self, info: &ChannelInfo) -> String {
        if !info.name.is_empty() {
            return info.name.clone();
        }
        match (info.role, self.preset.as_deref()) {
            (pb::channel::Role::Primary, Some(preset)) => preset_name(preset),
            _ => String::new(),
        }
    }

    /// A channel's index, by index or by name (either case).
    pub fn find_channel(&self, channel: &proto::ChannelRef) -> Option<u32> {
        match channel {
            proto::ChannelRef::Index(index) => self.channels.contains_key(index).then_some(*index),
            proto::ChannelRef::Name(wanted) => self
                .channels
                .iter()
                .find(|(_, info)| self.channel_name(info).eq_ignore_ascii_case(wanted))
                .map(|(index, _)| *index),
        }
    }

    /// Our radio's own metrics, as its node record has them.
    pub fn own_metrics(&self) -> Option<proto::Metrics> {
        self.nodes.get(&self.my_num?)?.metrics.clone()
    }

    /// The public key of node `num`, when the radio holds one.
    pub fn key_of(&self, num: u32) -> Option<Vec<u8>> {
        self.nodes.get(&num)?.public_key.clone()
    }

    /// Our own record's names after a `set_name` the radio took.
    pub fn set_own_names(&mut self, long_name: &str, short: Option<&str>) {
        let Some(num) = self.my_num else {
            return;
        };
        let node = self.nodes.entry(num).or_insert_with(|| Node { num, ..Node::default() });
        node.long_name = name(long_name);
        if let Some(short) = short {
            node.short_name = short_name(short);
        }
    }
}

/// `LONG_FAST` as the apps show it, `LongFast`.
fn preset_name(preset: &str) -> String {
    preset
        .split('_')
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            let mut chars = lower.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

/// A name within the protocol's limit.
fn name(text: &str) -> String {
    cut(text, proto::MAX_NAME)
}

/// A short name within the protocol's limit of characters.
fn short_name(text: &str) -> String {
    text.chars().take(proto::MAX_SHORT_NAME).collect()
}

/// Hops a packet took, when the firmware says where it started (2.3 and later).
fn hops(packet: &pb::MeshPacket) -> Option<u8> {
    if packet.hop_start == 0 || packet.hop_start < packet.hop_limit {
        return None;
    }
    u8::try_from(packet.hop_start - packet.hop_limit).ok()
}

/// A position in degrees, or `None` for none (no fix is 0, 0) or one out of range.
fn position(position: &pb::Position) -> Option<proto::Position> {
    let (lat_i, lon_i) = (position.latitude_i?, position.longitude_i?);
    if lat_i == 0 && lon_i == 0 {
        return None;
    }
    let (lat, lon) = (f64::from(lat_i) * 1e-7, f64::from(lon_i) * 1e-7);
    if !((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)) {
        return None;
    }
    let at = match (position.time, position.timestamp) {
        (0, 0) => None,
        (0, timestamp) => Some(u64::from(timestamp)),
        (time, _) => Some(u64::from(time)),
    };
    Some(proto::Position {
        lat,
        lon,
        alt_m: position.altitude,
        precision_m: precision_m(position.precision_bits),
        at,
    })
}

/// The firmware blurs a position to `bits` bits; about 23,906 km halved for each (13 bits is 2.9 km, 19 is 46 m).
/// 0 and 32 or more are no blur.
pub fn precision_m(bits: u32) -> Option<u32> {
    if bits == 0 || bits >= 32 {
        return None;
    }
    u32::try_from(23_905_787u64 >> bits).ok().map(|metres| metres.max(1))
}

fn percent(value: Option<f32>) -> Option<f32> {
    value
        .filter(|value| value.is_finite())
        .map(|value| value.clamp(0.0, 100.0))
}

fn metrics_of(device: &pb::DeviceMetrics, from: Option<String>) -> proto::Metrics {
    proto::Metrics {
        from,
        battery_level: device.battery_level.map(|level| level.min(101) as u8),
        voltage: device
            .voltage
            .filter(|volts| volts.is_finite() && (0.0..=100.0).contains(volts)),
        channel_utilization: percent(device.channel_utilization),
        air_util_tx: percent(device.air_util_tx),
        uptime_secs: device.uptime_seconds.map(u64::from),
    }
}

// ---- ToRadio ----

/// The handshake's start: send everything, then `config_complete_id` with `nonce`.
pub fn want_config(nonce: u32) -> pb::ToRadio {
    pb::ToRadio {
        payload_variant: Some(pb::to_radio::PayloadVariant::WantConfigId(nonce)),
    }
}

/// A keep-alive; the radio answers with its queue status. Nonce 0: the firmware takes 1 as "broadcast my node
/// info".
pub fn heartbeat() -> pb::ToRadio {
    pb::ToRadio {
        payload_variant: Some(pb::to_radio::PayloadVariant::Heartbeat(pb::Heartbeat { nonce: 0 })),
    }
}

/// Tells the radio this client is going.
pub fn disconnect() -> pb::ToRadio {
    pb::ToRadio {
        payload_variant: Some(pb::to_radio::PayloadVariant::Disconnect(true)),
    }
}

/// A text message. `public_key` asks for PKC to that key: the firmware refuses the send (PKI_FAILED) rather than
/// send it to another key, so it also pins the key the helper knows.
pub struct TextSend<'a> {
    pub id: u32,
    pub to: u32,
    pub channel: u32,
    pub text: &'a str,
    pub want_ack: bool,
    pub hop_limit: u32,
    pub public_key: Option<Vec<u8>>,
}

pub fn text_packet(send: TextSend<'_>) -> pb::ToRadio {
    let pkc = send.public_key.is_some();
    packet(pb::MeshPacket {
        to: send.to,
        channel: if pkc { 0 } else { send.channel },
        id: send.id,
        hop_limit: send.hop_limit,
        want_ack: send.want_ack,
        priority: pb::mesh_packet::Priority::Reliable as i32,
        public_key: send.public_key.unwrap_or_default(),
        pki_encrypted: pkc,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::TextMessageApp as i32,
            payload: send.text.as_bytes().to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    })
}

/// An admin message to our own radio. From the client API it needs no session key; that is for a remote node's.
pub fn admin_packet(id: u32, my_num: u32, admin: pb::admin_message::PayloadVariant) -> pb::ToRadio {
    let message = pb::AdminMessage {
        payload_variant: Some(admin),
        ..pb::AdminMessage::default()
    };
    packet(pb::MeshPacket {
        to: my_num,
        id,
        hop_limit: 0,
        priority: pb::mesh_packet::Priority::Reliable as i32,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::AdminApp as i32,
            payload: message.encode_to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    })
}

/// `set_owner`: the long name, and the short name when given (the firmware keeps a field left empty).
pub fn set_owner(long_name: &str, short: Option<&str>) -> pb::admin_message::PayloadVariant {
    pb::admin_message::PayloadVariant::SetOwner(pb::User {
        long_name: long_name.to_string(),
        short_name: short.unwrap_or_default().to_string(),
        ..pb::User::default()
    })
}

/// `set_fixed_position`.
pub fn set_fixed_position(position: &proto::Position, now: u64) -> pb::admin_message::PayloadVariant {
    let at = position.at.unwrap_or(now);
    pb::admin_message::PayloadVariant::SetFixedPosition(pb::Position {
        latitude_i: Some((position.lat * 1e7).round() as i32),
        longitude_i: Some((position.lon * 1e7).round() as i32),
        altitude: position.alt_m,
        time: u32::try_from(at).unwrap_or(0),
        ..pb::Position::default()
    })
}

fn packet(packet: pb::MeshPacket) -> pb::ToRadio {
    pb::ToRadio {
        payload_variant: Some(pb::to_radio::PayloadVariant::Packet(packet)),
    }
}

/// A routing error's name (`MAX_RETRANSMIT`), or its number when this build does not know it.
pub fn routing_error_name(error: i32) -> String {
    match pb::routing::Error::try_from(error) {
        Ok(known) => known.as_str_name().to_string(),
        Err(_) => format!("ERROR_{error}"),
    }
}

#[cfg(test)]
#[path = "radio_tests.rs"]
mod tests;
