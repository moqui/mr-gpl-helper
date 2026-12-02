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

use super::*;

const ME: u32 = 0x0a0b_0c0d;
const ALICE: u32 = 0x1111_2222;

fn key(seed: u8) -> Vec<u8> {
    (0..32u8).map(|index| seed.wrapping_add(index)).collect()
}

fn from_radio(variant: pb::from_radio::PayloadVariant) -> pb::FromRadio {
    pb::FromRadio {
        id: 0,
        payload_variant: Some(variant),
    }
}

/// A radio after a handshake: our node, Alice with a key, a primary and a secondary channel.
fn radio() -> Radio {
    use pb::from_radio::PayloadVariant as V;
    let mut radio = Radio::default();
    let msgs = vec![
        V::MyInfo(pb::MyNodeInfo {
            my_node_num: ME,
            ..pb::MyNodeInfo::default()
        }),
        V::NodeInfo(pb::NodeInfo {
            num: ME,
            user: Some(pb::User {
                long_name: "Site Hub".to_string(),
                short_name: "HUB".to_string(),
                public_key: key(1),
                ..pb::User::default()
            }),
            ..pb::NodeInfo::default()
        }),
        V::NodeInfo(pb::NodeInfo {
            num: ALICE,
            user: Some(pb::User {
                long_name: "Alice".to_string(),
                short_name: "AL".to_string(),
                public_key: key(2),
                role: pb::config::device_config::Role::ClientMute as i32,
                ..pb::User::default()
            }),
            last_heard: 1_700_000_000,
            ..pb::NodeInfo::default()
        }),
        V::Channel(pb::Channel {
            index: 0,
            role: pb::channel::Role::Primary as i32,
            settings: Some(pb::ChannelSettings {
                psk: vec![1],
                ..pb::ChannelSettings::default()
            }),
        }),
        V::Channel(pb::Channel {
            index: 1,
            role: pb::channel::Role::Secondary as i32,
            settings: Some(pb::ChannelSettings {
                name: "Ops".to_string(),
                psk: key(9),
                ..pb::ChannelSettings::default()
            }),
        }),
        V::Config(pb::Config {
            payload_variant: Some(pb::config::PayloadVariant::Lora(pb::config::LoRaConfig {
                use_preset: true,
                modem_preset: pb::config::lo_ra_config::ModemPreset::MediumFast as i32,
                region: pb::config::lo_ra_config::RegionCode::Eu868 as i32,
                hop_limit: 5,
                ..pb::config::LoRaConfig::default()
            })),
        }),
    ];
    for msg in msgs {
        let effects = radio.apply(from_radio(msg), false, 0);
        assert!(effects.is_empty(), "{effects:?}");
    }
    radio
}

fn events(effects: Vec<Effect>) -> Vec<proto::FromHelper> {
    effects
        .into_iter()
        .map(|effect| match effect {
            Effect::Event(line) => line,
            other => panic!("not an event: {other:?}"),
        })
        .collect()
}

/// Every line the helper writes must read back the same through mr-moqui's decoder, checks included.
fn round_trip(line: &proto::FromHelper) {
    let text = line.encode().unwrap();
    assert!(!text.contains('\n'));
    assert_eq!(&proto::FromHelper::decode(&text).unwrap(), line, "{text}");
}

#[test]
fn addresses() {
    assert_eq!(address(0x0a0b_0c0d), "!0a0b0c0d");
    assert_eq!(address(1), "!00000001");
    assert_eq!(parse_address("!0A0B0C0D"), Some(0x0a0b_0c0d));
    assert_eq!(parse_address("!ffffffff"), Some(BROADCAST));
    for bad in ["0a0b0c0d", "!0a0b0c0", "!0a0b0c0d0", "!0a0b0c0g", "!+a0b0c0d", ""] {
        assert_eq!(parse_address(bad), None, "{bad}");
    }
}

#[test]
fn identity_and_settings() {
    let radio = radio();
    let identity = radio.identity().unwrap();
    assert_eq!(identity.address, "!0a0b0c0d");
    assert_eq!(identity.name, "Site Hub");
    assert_eq!(identity.short_name.as_deref(), Some("HUB"));
    assert_eq!(identity.public_key, key_hex(&key(1)));
    assert_eq!(radio.region.as_deref(), Some("EU_868"));
    assert_eq!(radio.preset.as_deref(), Some("MEDIUM_FAST"));
    assert_eq!(radio.hop_limit, 5);
    round_trip(&proto::FromHelper::Identity(proto::IdentityReply { id: 1, identity }));
}

#[test]
fn channels_carry_no_keys() {
    let radio = radio();
    let channels = radio.channel_list();
    assert_eq!(
        channels,
        vec![
            proto::Channel {
                index: 0,
                name: "MediumFast".to_string(),
                role: Some("primary".to_string()),
            },
            proto::Channel {
                index: 1,
                name: "Ops".to_string(),
                role: Some("secondary".to_string()),
            },
        ]
    );
    assert_eq!(radio.find_channel(&proto::ChannelRef::Name("ops".to_string())), Some(1));
    assert_eq!(
        radio.find_channel(&proto::ChannelRef::Name("mediumfast".to_string())),
        Some(0)
    );
    assert_eq!(radio.find_channel(&proto::ChannelRef::Index(1)), Some(1));
    assert_eq!(radio.find_channel(&proto::ChannelRef::Index(2)), None);
    let line = proto::FromHelper::Channels(proto::Channels { id: 3, channels });
    round_trip(&line);
    assert!(!line.encode().unwrap().contains("psk"));
    // A channel disabled later goes.
    let mut radio = radio;
    radio.apply(
        from_radio(pb::from_radio::PayloadVariant::Channel(pb::Channel {
            index: 1,
            role: pb::channel::Role::Disabled as i32,
            settings: None,
        })),
        true,
        0,
    );
    assert_eq!(radio.channel_list().len(), 1);
}

#[test]
fn contacts_from_node_info() {
    let radio = radio();
    let contacts = radio.contacts();
    assert_eq!(contacts.len(), 1, "our own node is not a contact");
    assert_eq!(contacts[0].address, "!11112222");
    assert_eq!(contacts[0].name, "Alice");
    assert_eq!(contacts[0].role.as_deref(), Some("client_mute"));
    assert_eq!(contacts[0].public_key, key_hex(&key(2)));
    for line in proto::contacts_lines(4, contacts) {
        round_trip(&line);
    }
}

fn text_packet(from: u32, to: u32, text: &str) -> pb::MeshPacket {
    pb::MeshPacket {
        from,
        to,
        id: 77,
        rx_time: 1_700_000_500,
        rx_snr: 5.5,
        rx_rssi: -101,
        hop_start: 3,
        hop_limit: 1,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::TextMessageApp as i32,
            payload: text.as_bytes().to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    }
}

fn apply_packet(radio: &mut Radio, packet: pb::MeshPacket) -> Vec<Effect> {
    radio.apply(
        from_radio(pb::from_radio::PayloadVariant::Packet(packet)),
        true,
        1_700_000_600,
    )
}

#[test]
fn pkc_direct_message_carries_the_key() {
    let mut radio = radio();
    let mut packet = text_packet(ALICE, ME, "hello hub");
    packet.pki_encrypted = true;
    packet.public_key = key(2);
    let lines = events(apply_packet(&mut radio, packet));
    let proto::FromHelper::Message(message) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert_eq!(message.from, "!11112222");
    assert_eq!(message.text, "hello hub");
    assert!(message.pkc);
    assert_eq!(message.public_key, key_hex(&key(2)));
    assert_eq!(message.channel, None);
    assert_eq!(message.hops, Some(2));
    assert_eq!(message.received_at, Some(1_700_000_500));
    round_trip(&lines[0]);
}

#[test]
fn direct_message_without_pkc_is_not_trusted() {
    let mut radio = radio();
    // Under a channel key: no PKC, whatever the node database holds for the sender.
    let lines = events(apply_packet(&mut radio, text_packet(ALICE, ME, "plain")));
    let proto::FromHelper::Message(message) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert!(!message.pkc);
    assert_eq!(message.public_key, None);
    // Marked PKI but with no key given: not PKC either.
    let mut packet = text_packet(ALICE, ME, "keyless");
    packet.pki_encrypted = true;
    let lines = events(apply_packet(&mut radio, packet));
    let proto::FromHelper::Message(message) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert!(!message.pkc);
    round_trip(&lines[0]);
}

#[test]
fn channel_message() {
    let mut radio = radio();
    let mut packet = text_packet(ALICE, BROADCAST, "all hands");
    packet.channel = 1;
    // A channel message is never PKC, even if a packet says so.
    packet.pki_encrypted = true;
    packet.public_key = key(2);
    let lines = events(apply_packet(&mut radio, packet));
    let proto::FromHelper::Message(message) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert_eq!(message.channel, Some(proto::ChannelRef::Index(1)));
    assert!(!message.pkc);
    round_trip(&lines[0]);
}

#[test]
fn passed_over() {
    let mut radio = radio();
    // Our own echo, someone else's direct message, a reaction, an undecoded packet.
    assert!(apply_packet(&mut radio, text_packet(ME, BROADCAST, "echo")).is_empty());
    assert!(apply_packet(&mut radio, text_packet(ALICE, 0x5555_6666, "not ours")).is_empty());
    let mut reaction = text_packet(ALICE, ME, "+1");
    if let Some(pb::mesh_packet::PayloadVariant::Decoded(data)) = reaction.payload_variant.as_mut() {
        data.emoji = 1;
    }
    assert!(apply_packet(&mut radio, reaction).is_empty());
    let encrypted = pb::MeshPacket {
        from: ALICE,
        to: ME,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Encrypted(vec![1, 2, 3])),
        ..pb::MeshPacket::default()
    };
    assert!(apply_packet(&mut radio, encrypted).is_empty());
}

#[test]
fn untrusted_text_and_names_are_bounded() {
    let mut radio = radio();
    let long = "é".repeat(800);
    let mut packet = text_packet(ALICE, ME, &long);
    // Not UTF-8 either.
    if let Some(pb::mesh_packet::PayloadVariant::Decoded(data)) = packet.payload_variant.as_mut() {
        data.payload.extend([0xFF, 0xFE]);
    }
    let lines = events(apply_packet(&mut radio, packet));
    round_trip(&lines[0]);
    let user = pb::User {
        long_name: "N".repeat(300),
        short_name: "ABCDEFG".to_string(),
        public_key: vec![1, 2, 3],
        ..pb::User::default()
    };
    let node = pb::MeshPacket {
        from: ALICE,
        to: BROADCAST,
        rx_snr: f32::NAN,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::NodeinfoApp as i32,
            payload: user.encode_to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    };
    let lines = events(apply_packet(&mut radio, node));
    let proto::FromHelper::Node(contact) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert_eq!(contact.name.len(), proto::MAX_NAME);
    assert_eq!(contact.short_name.as_deref(), Some("ABCD"));
    // A key of the wrong length is no key; the one the radio had stays.
    assert_eq!(contact.public_key, key_hex(&key(2)));
    round_trip(&lines[0]);
}

#[test]
fn positions_and_metrics() {
    let mut radio = radio();
    let position = pb::Position {
        latitude_i: Some(-337_000_000),
        longitude_i: Some(1_512_000_000),
        altitude: Some(30),
        time: 1_700_000_000,
        precision_bits: 19,
        ..pb::Position::default()
    };
    let packet = pb::MeshPacket {
        from: ALICE,
        to: BROADCAST,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::PositionApp as i32,
            payload: position.encode_to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    };
    let lines = events(apply_packet(&mut radio, packet));
    let proto::FromHelper::Position(report) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert!((report.position.lat + 33.7).abs() < 1e-6);
    assert!((report.position.lon - 151.2).abs() < 1e-6);
    assert_eq!(report.position.precision_m, Some(45));
    round_trip(&lines[0]);
    assert_eq!(precision_m(13), Some(2918));
    assert_eq!(precision_m(0), None);
    assert_eq!(precision_m(32), None);

    let telemetry = pb::Telemetry {
        time: 0,
        variant: Some(pb::telemetry::Variant::DeviceMetrics(pb::DeviceMetrics {
            battery_level: Some(250),
            voltage: Some(f32::INFINITY),
            channel_utilization: Some(140.0),
            air_util_tx: Some(2.5),
            uptime_seconds: Some(99),
        })),
    };
    let packet = pb::MeshPacket {
        from: ALICE,
        to: BROADCAST,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::TelemetryApp as i32,
            payload: telemetry.encode_to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    };
    let lines = events(apply_packet(&mut radio, packet));
    let proto::FromHelper::Metrics(metrics) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert_eq!(metrics.from.as_deref(), Some("!11112222"));
    assert_eq!(metrics.battery_level, Some(101));
    assert_eq!(metrics.voltage, None);
    assert_eq!(metrics.channel_utilization, Some(100.0));
    round_trip(&lines[0]);
}

#[test]
fn routing_answers() {
    let mut radio = radio();
    let routing = pb::Routing {
        variant: Some(pb::routing::Variant::ErrorReason(
            pb::routing::Error::MaxRetransmit as i32,
        )),
    };
    let packet = pb::MeshPacket {
        from: ME,
        to: ME,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::RoutingApp as i32,
            payload: routing.encode_to_vec(),
            request_id: 4242,
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    };
    let effects = apply_packet(&mut radio, packet);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Routing {
            request_id: 4242,
            from: ME,
            error: 5
        }]
    ));
    assert_eq!(routing_error_name(5), "MAX_RETRANSMIT");
    assert_eq!(routing_error_name(39), "PKI_SEND_FAIL_PUBLIC_KEY");
    assert_eq!(routing_error_name(999), "ERROR_999");
}

#[test]
fn private_key_is_not_kept() {
    let mut radio = Radio::default();
    let private = key(0xA0);
    radio.apply(
        from_radio(pb::from_radio::PayloadVariant::Config(pb::Config {
            payload_variant: Some(pb::config::PayloadVariant::Security(pb::config::SecurityConfig {
                public_key: key(1),
                private_key: private.clone(),
                ..pb::config::SecurityConfig::default()
            })),
        })),
        false,
        0,
    );
    let kept = format!("{radio:?}");
    let private_hex = key_hex(&private).unwrap();
    let private_debug = format!("{private:?}");
    assert!(!kept.contains(&private_hex) && !kept.contains(&private_debug[1..20]));
}

#[test]
fn packets_to_the_radio() {
    let msg = text_packet_to_radio();
    let Some(pb::to_radio::PayloadVariant::Packet(packet)) = msg.payload_variant else {
        panic!();
    };
    assert!(packet.pki_encrypted);
    assert_eq!(packet.public_key, key(2));
    assert_eq!(packet.channel, 0);
    assert_eq!(packet.hop_limit, 3);
    assert!(packet.want_ack);
    let encoded = msg_len(&text_packet(ALICE, ME, &"x".repeat(TEXT_MAX)));
    assert!(encoded < crate::meshtastic::framing::MAX_FRAME);
}

fn text_packet_to_radio() -> pb::ToRadio {
    super::text_packet(TextSend {
        id: 9,
        to: ALICE,
        channel: 1,
        text: "hi",
        want_ack: true,
        hop_limit: 3,
        public_key: Some(key(2)),
    })
}

fn msg_len(packet: &pb::MeshPacket) -> usize {
    pb::ToRadio {
        payload_variant: Some(pb::to_radio::PayloadVariant::Packet(packet.clone())),
    }
    .encode_to_vec()
    .len()
}

#[test]
fn mqtt_messages_are_never_pkc() {
    let mut radio = radio();
    let mut packet = text_packet(ALICE, ME, "via a broker");
    packet.pki_encrypted = true;
    packet.public_key = key(2);
    packet.via_mqtt = true;
    let lines = events(apply_packet(&mut radio, packet));
    let proto::FromHelper::Message(message) = &lines[0] else {
        panic!("{lines:?}");
    };
    assert!(!message.pkc);
    assert_eq!(message.public_key, None);
}

#[test]
fn mesh_node_info_never_replaces_a_key() {
    let mut radio = radio();
    let user = pb::User {
        long_name: "Mallory".to_string(),
        public_key: key(0x66),
        ..pb::User::default()
    };
    let packet = pb::MeshPacket {
        from: ALICE,
        to: BROADCAST,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::NodeinfoApp as i32,
            payload: user.encode_to_vec(),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    };
    apply_packet(&mut radio, packet);
    assert_eq!(radio.key_of(ALICE), Some(key(2)));
}

#[test]
fn passwords_and_keys_in_configuration_are_not_kept() {
    let mut radio = Radio::default();
    let wifi = format!("{}{}", "wifi-", "pass-for-test");
    let mqtt = format!("{}{}", "mqtt-", "pass-for-test");
    radio.apply(
        from_radio(pb::from_radio::PayloadVariant::Config(pb::Config {
            payload_variant: Some(pb::config::PayloadVariant::Network(pb::config::NetworkConfig {
                wifi_psk: wifi.clone(),
                ..pb::config::NetworkConfig::default()
            })),
        })),
        false,
        0,
    );
    radio.apply(
        from_radio(pb::from_radio::PayloadVariant::ModuleConfig(pb::ModuleConfig {
            payload_variant: Some(pb::module_config::PayloadVariant::Mqtt(pb::module_config::MqttConfig {
                password: mqtt.clone(),
                ..pb::module_config::MqttConfig::default()
            })),
        })),
        false,
        0,
    );
    let kept = format!("{radio:?}");
    assert!(!kept.contains(&wifi) && !kept.contains(&mqtt));
}

#[test]
fn a_pkc_message_with_a_new_key_updates_the_node() {
    let mut radio = radio();
    let mut packet = text_packet(ALICE, ME, "new key");
    packet.pki_encrypted = true;
    packet.public_key = key(0x40);
    let lines = events(apply_packet(&mut radio, packet.clone()));
    assert_eq!(lines.len(), 2, "{lines:?}");
    let proto::FromHelper::Node(contact) = &lines[1] else {
        panic!("{lines:?}");
    };
    assert_eq!(contact.public_key, key_hex(&key(0x40)));
    assert_eq!(radio.key_of(ALICE), Some(key(0x40)));
    // The same key again is no news.
    assert_eq!(events(apply_packet(&mut radio, packet)).len(), 1);
}

#[test]
fn scrub_zeroes_every_secret() {
    use pb::from_radio::PayloadVariant as V;
    let secret = key(0xA0);
    let text = format!("{}{}", "pass-", "for-test");
    let mut msgs = vec![
        V::Channel(pb::Channel {
            settings: Some(pb::ChannelSettings {
                psk: secret.clone(),
                ..pb::ChannelSettings::default()
            }),
            ..pb::Channel::default()
        }),
        V::Config(pb::Config {
            payload_variant: Some(pb::config::PayloadVariant::Security(pb::config::SecurityConfig {
                private_key: secret.clone(),
                ..pb::config::SecurityConfig::default()
            })),
        }),
        V::Config(pb::Config {
            payload_variant: Some(pb::config::PayloadVariant::Network(pb::config::NetworkConfig {
                wifi_psk: text.clone(),
                ..pb::config::NetworkConfig::default()
            })),
        }),
        V::ModuleConfig(pb::ModuleConfig {
            payload_variant: Some(pb::module_config::PayloadVariant::Mqtt(pb::module_config::MqttConfig {
                password: text.clone(),
                ..pb::module_config::MqttConfig::default()
            })),
        }),
    ];
    for variant in msgs.drain(..) {
        let mut msg = from_radio(variant);
        scrub(&mut msg);
        let shown = format!("{msg:?}");
        assert!(
            !shown.contains(&text) && !shown.contains(&format!("{:?}", &secret[..8])[1..20]),
            "{shown}"
        );
    }
}
