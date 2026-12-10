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

//! `moqui-gpl-helper meshtastic` against the fake radio: the helper's loop run in this process over pipes (and once as
//! the built binary), its lines read back through mr-moqui's protocol decoder. Each test takes well under a second
//! or two; the timings are shortened through `Options`.

use std::io::{BufRead, BufReader, PipeWriter, Write};
use std::process::{Command as Process, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use meshtastic::protobufs as pb;
use moqui_mesh::helper::proto::{self, ChannelRef, Command, ErrorCode, FromHelper, Outcome, Request};
use mr_gpl_helper::meshtastic::fake::{self, AckMode, FakeConfig, FakeRadio};
use mr_gpl_helper::meshtastic::link::{Connector, TcpConnector};
use mr_gpl_helper::meshtastic::{run, Exit, Options};

const WAIT: Duration = Duration::from_secs(5);
const ME: u32 = 0x0a0b_0c0d;
const ALICE: u32 = 0x1111_2222;
const REPEATER: u32 = 0x3333_4444;

fn options() -> Options {
    Options {
        ack_timeout: Duration::from_millis(600),
        queue_wait: Duration::from_millis(400),
        handshake_timeout: Duration::from_secs(2),
        heartbeat: Duration::from_millis(150),
        silence: Duration::from_secs(5),
        stable: Duration::from_secs(60),
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
    }
}

/// The helper running in a thread, mr-moqui's side of its pipes, and every line it wrote.
struct Helper {
    stdin: Option<PipeWriter>,
    lines: Receiver<String>,
    seen: Vec<String>,
    run: Option<JoinHandle<Exit>>,
    next_id: u64,
}

impl Helper {
    fn start(connector: Arc<dyn Connector>, options: Options) -> Helper {
        let (stdin_reader, stdin) = std::io::pipe().unwrap();
        let (stdout_reader, stdout) = std::io::pipe().unwrap();
        let run = thread::spawn(move || run(connector, options, Box::new(stdin_reader), Box::new(stdout)));
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout_reader).lines() {
                let Ok(line) = line else {
                    return;
                };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Helper {
            stdin: Some(stdin),
            lines,
            seen: Vec::new(),
            run: Some(run),
            next_id: 0,
        }
    }

    fn tcp(radio: &FakeRadio) -> Helper {
        Helper::tcp_with(radio, options())
    }

    fn tcp_with(radio: &FakeRadio, options: Options) -> Helper {
        let addr = radio.listen_tcp().unwrap();
        Helper::start(Arc::new(TcpConnector::parse(&addr.to_string()).unwrap()), options)
    }

    /// Started, hello answered, and the link up.
    fn ready(radio: &FakeRadio) -> Helper {
        Helper::ready_with(radio, options())
    }

    fn ready_with(radio: &FakeRadio, options: Options) -> Helper {
        let mut helper = Helper::tcp_with(radio, options);
        helper.hello();
        helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));
        helper
    }

    fn raw(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, command: Command) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let line = Request::new(id, command).encode().unwrap();
        self.raw(&line);
        id
    }

    fn hello(&mut self) -> proto::HelperHello {
        let id = self.send(Command::Hello(proto::ClientHello::new("mr-moqui", "test")));
        match self.answer(id) {
            FromHelper::Hello(hello) => hello,
            other => panic!("not a hello: {other:?}"),
        }
    }

    fn next(&mut self) -> FromHelper {
        let text = self
            .lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|_| panic!("no line from the helper; seen {:#?}", self.seen));
        let line = FromHelper::decode(&text).unwrap_or_else(|err| panic!("mr-moqui refuses {text}: {err}"));
        self.seen.push(text);
        line
    }

    /// The first line matching, passing over the others.
    fn wait_for(&mut self, wanted: impl Fn(&FromHelper) -> bool) -> FromHelper {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            let line = self.next();
            if wanted(&line) {
                return line;
            }
        }
        panic!("no such line; seen {:#?}", self.seen);
    }

    /// The next answer to `id` (not a delivery, which comes later).
    fn answer(&mut self, id: u64) -> FromHelper {
        self.wait_for(|line| line.request_id() == Some(id) && !matches!(line, FromHelper::Delivery(_)))
    }

    fn delivery(&mut self, id: u64) -> proto::Delivery {
        match self.wait_for(|line| matches!(line, FromHelper::Delivery(delivery) if delivery.id == id)) {
            FromHelper::Delivery(delivery) => delivery,
            _ => unreachable!(),
        }
    }

    fn message(&mut self) -> proto::Message {
        match self.wait_for(|line| matches!(line, FromHelper::Message(_))) {
            FromHelper::Message(message) => message,
            _ => unreachable!(),
        }
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn join(&mut self) -> Exit {
        let run = self.run.take().unwrap();
        let deadline = Instant::now() + WAIT;
        while !run.is_finished() {
            assert!(Instant::now() < deadline, "the helper did not end");
            thread::sleep(Duration::from_millis(10));
        }
        run.join().unwrap()
    }

    /// Everything written so far, the rest of the lines read too.
    fn all_output(&mut self) -> String {
        while let Ok(text) = self.lines.recv_timeout(Duration::from_millis(100)) {
            self.seen.push(text);
        }
        self.seen.join("\n")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn accepted(line: FromHelper) -> proto::Accepted {
    match line {
        FromHelper::Accepted(accepted) => accepted,
        other => panic!("not accepted: {other:?}"),
    }
}

fn error_code(line: FromHelper) -> ErrorCode {
    match line {
        FromHelper::Error(error) => error.code,
        other => panic!("not an error: {other:?}"),
    }
}

fn direct(to: u32, text: &str, want_ack: bool) -> Command {
    Command::SendDirect(proto::SendDirect {
        to: format!("!{to:08x}"),
        text: text.to_string(),
        want_ack,
    })
}

#[test]
fn handshake_identity_contacts_channels() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::tcp(&radio);
    let hello = helper.hello();
    assert_eq!(hello.protocol, proto::PROTOCOL_VERSION);
    assert_eq!(hello.network, "meshtastic");
    assert_eq!(hello.helper, "moqui-gpl-helper meshtastic");
    let limits = hello.limits.unwrap();
    assert_eq!(limits.direct_text_max, Some(200));
    assert_eq!(limits.in_flight, Some(8));
    let FromHelper::Link(link) = helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up)) else {
        unreachable!()
    };
    let identity = link.identity.unwrap();
    assert_eq!(identity.address, "!0a0b0c0d");
    assert_eq!(identity.name, "Site Hub");
    assert_eq!(identity.public_key, Some(hex(&fake::test_key(0x10))));

    let id = helper.send(Command::GetIdentity);
    let FromHelper::Identity(reply) = helper.answer(id) else {
        panic!()
    };
    assert_eq!(reply.identity, identity);

    let id = helper.send(Command::ListContacts);
    let FromHelper::Contacts(contacts) = helper.answer(id) else {
        panic!()
    };
    assert!(!contacts.more);
    let addresses: Vec<&str> = contacts
        .contacts
        .iter()
        .map(|contact| contact.address.as_str())
        .collect();
    assert_eq!(
        addresses,
        vec!["!11112222", "!33334444"],
        "heard most recently first, ours left out"
    );
    let alice = &contacts.contacts[0];
    assert_eq!(alice.name, "Alice Handheld");
    assert_eq!(alice.short_name.as_deref(), Some("ALC"));
    assert_eq!(alice.public_key, Some(hex(&fake::test_key(0x30))));
    assert_eq!(alice.last_heard, Some(1_700_000_100));
    assert_eq!(alice.hops, Some(1));
    let position = alice.position.as_ref().unwrap();
    assert!((position.lat - 40.5).abs() < 1e-6 && (position.lon + 111.0).abs() < 1e-6);
    assert_eq!(position.precision_m, Some(2918));
    assert_eq!(contacts.contacts[1].public_key, None);

    let id = helper.send(Command::ListChannels);
    let FromHelper::Channels(channels) = helper.answer(id) else {
        panic!()
    };
    let names: Vec<(u32, &str)> = channels
        .channels
        .iter()
        .map(|channel| (channel.index, channel.name.as_str()))
        .collect();
    assert_eq!(names, vec![(0, "LongFast"), (1, "Ops")]);

    let id = helper.send(Command::GetStatus);
    let FromHelper::Status(status) = helper.answer(id) else {
        panic!()
    };
    assert!(status.connected);
    assert_eq!(status.firmware.as_deref(), Some("2.8.3.65961e2"));
    assert_eq!(status.region.as_deref(), Some("US"));
    assert_eq!(status.preset.as_deref(), Some("LONG_FAST"));
    let metrics = status.metrics.unwrap();
    assert_eq!(metrics.battery_level, Some(101));
    assert_eq!(metrics.air_util_tx, Some(1.5));

    // No key of a channel and not the radio's private key, anywhere in what mr-moqui got.
    let output = helper.all_output();
    let config = radio.config();
    assert!(!output.contains(&hex(&config.private_key)));
    assert!(!output.contains(&hex(&fake::test_key(0xC0))));
    assert!(!output.contains("psk"));
}

#[test]
fn direct_message_out_with_pkc_and_ack() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    let id = helper.send(direct(ALICE, "on my way", true));
    let took = accepted(helper.answer(id));
    let delivery = helper.delivery(id);
    assert_eq!(delivery.outcome, Outcome::Delivered);
    assert_eq!(delivery.reason, None);

    let packets = radio.packets();
    let packet = packets.iter().find(|packet| Some(packet.id) == took.packet_id).unwrap();
    assert_eq!(packet.to, ALICE);
    assert!(packet.want_ack);
    assert!(packet.pki_encrypted, "Alice's key is known: PKC");
    assert_eq!(packet.public_key, fake::test_key(0x30));
    assert_eq!(packet.hop_limit, 3);
    let Some(pb::mesh_packet::PayloadVariant::Decoded(data)) = &packet.payload_variant else {
        panic!()
    };
    assert_eq!(data.portnum, pb::PortNum::TextMessageApp as i32);
    assert_eq!(data.payload, b"on my way");

    // A node with no key known: sent under the channel's key, no PKC asked for.
    let id = helper.send(direct(REPEATER, "ping", false));
    let took = accepted(helper.answer(id));
    let packet = radio
        .packets()
        .into_iter()
        .find(|packet| Some(packet.id) == took.packet_id)
        .unwrap();
    assert!(!packet.pki_encrypted && packet.public_key.is_empty() && !packet.want_ack);
}

#[test]
fn delivery_outcomes() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);

    radio.set_ack(AckMode::Nak(pb::routing::Error::MaxRetransmit));
    let id = helper.send(direct(ALICE, "one", true));
    accepted(helper.answer(id));
    let delivery = helper.delivery(id);
    assert_eq!(delivery.outcome, Outcome::Failed);
    assert_eq!(delivery.reason.as_deref(), Some("MAX_RETRANSMIT"));

    // Only a neighbour heard passing it on, then nothing: relayed once the wait is over.
    radio.set_ack(AckMode::Implicit);
    let id = helper.send(direct(ALICE, "two", true));
    accepted(helper.answer(id));
    assert_eq!(helper.delivery(id).outcome, Outcome::Relayed);

    // Passed on, then acknowledged: delivered.
    radio.set_ack(AckMode::ImplicitThenAck);
    let id = helper.send(direct(ALICE, "three", true));
    accepted(helper.answer(id));
    assert_eq!(helper.delivery(id).outcome, Outcome::Delivered);

    // Nothing at all.
    radio.set_ack(AckMode::Silent);
    let id = helper.send(direct(ALICE, "four", true));
    accepted(helper.answer(id));
    let delivery = helper.delivery(id);
    assert_eq!(delivery.outcome, Outcome::Failed);
    assert_eq!(delivery.reason.as_deref(), Some("no acknowledgement in time"));
}

#[test]
fn direct_messages_in() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);

    let mut packet = fake::text_from(ALICE, ME, 0, "need water at camp 2");
    packet.pki_encrypted = true;
    packet.public_key = fake::test_key(0x30);
    assert!(radio.inject_packet(packet));
    let message = helper.message();
    assert_eq!(message.from, "!11112222");
    assert_eq!(message.text, "need water at camp 2");
    assert_eq!(message.channel, None);
    assert!(message.pkc);
    assert_eq!(message.public_key, Some(hex(&fake::test_key(0x30))));
    assert_eq!(message.hops, Some(1));
    assert_eq!(message.rssi, Some(-90));

    // Under a channel's key: a direct message, not PKC.
    assert!(radio.inject_packet(fake::text_from(REPEATER, ME, 0, "plain")));
    let message = helper.message();
    assert_eq!(message.from, "!33334444");
    assert!(!message.pkc);
    assert_eq!(message.public_key, None);
}

#[test]
fn channel_messages_each_way() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);

    assert!(radio.inject_packet(fake::text_from(ALICE, u32::MAX, 1, "ops check")));
    let message = helper.message();
    assert_eq!(message.channel, Some(ChannelRef::Index(1)));
    assert!(!message.pkc);

    let id = helper.send(Command::SendChannel(proto::SendChannel {
        channel: ChannelRef::Name("ops".to_string()),
        text: "copy".to_string(),
    }));
    let took = accepted(helper.answer(id));
    let packet = radio
        .packets()
        .into_iter()
        .find(|packet| Some(packet.id) == took.packet_id)
        .unwrap();
    assert_eq!(packet.to, u32::MAX);
    assert_eq!(packet.channel, 1);
    assert!(!packet.want_ack && !packet.pki_encrypted);

    let id = helper.send(Command::SendChannel(proto::SendChannel {
        channel: ChannelRef::Index(0),
        text: "primary".to_string(),
    }));
    accepted(helper.answer(id));

    for channel in [ChannelRef::Index(2), ChannelRef::Name("Nope".to_string())] {
        let id = helper.send(Command::SendChannel(proto::SendChannel {
            channel,
            text: "x".to_string(),
        }));
        assert_eq!(error_code(helper.answer(id)), ErrorCode::UnknownChannel);
    }
}

#[test]
fn refusals() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::tcp(&radio);
    // Nothing before hello.
    let id = helper.send(Command::GetIdentity);
    assert_eq!(error_code(helper.answer(id)), ErrorCode::BadRequest);
    helper.hello();
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));

    let id = helper.send(direct(ALICE, &"x".repeat(201), false));
    assert_eq!(error_code(helper.answer(id)), ErrorCode::TooLong);
    let id = helper.send(direct(ALICE, "", false));
    assert_eq!(error_code(helper.answer(id)), ErrorCode::BadRequest);
    for to in ["alice", "!ffffffff", "!0a0b0c0d"] {
        let id = helper.send(Command::SendDirect(proto::SendDirect {
            to: to.to_string(),
            text: "x".to_string(),
            want_ack: false,
        }));
        assert_eq!(error_code(helper.answer(id)), ErrorCode::UnknownNode, "{to}");
    }
    let id = helper.send(Command::Unknown {
        type_name: "reboot_radio".to_string(),
        fields: Default::default(),
    });
    assert_eq!(error_code(helper.answer(id)), ErrorCode::Unsupported);
    // A line that is not a command at all, and a known command with a field of the wrong kind.
    helper.raw("not json");
    helper.raw(r#"{"type":"send_direct","id":99,"to":5,"text":"x"}"#);
    assert_eq!(error_code(helper.answer(99)), ErrorCode::BadRequest);
    // Still answering.
    let id = helper.send(Command::GetStatus);
    assert!(matches!(helper.answer(id), FromHelper::Status(_)));
}

#[test]
fn in_flight_limit() {
    let mut config = FakeConfig::standard();
    config.ack = AckMode::Silent;
    let radio = FakeRadio::new(config);
    let mut helper = Helper::ready(&radio);
    for index in 0..8 {
        let id = helper.send(direct(ALICE, &format!("m{index}"), true));
        accepted(helper.answer(id));
    }
    let id = helper.send(direct(ALICE, "ninth", true));
    assert_eq!(error_code(helper.answer(id)), ErrorCode::Busy);
    // One without an acknowledgement still goes.
    let id = helper.send(direct(ALICE, "no ack", false));
    accepted(helper.answer(id));
}

#[test]
fn set_name_and_position() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    let id = helper.send(Command::SetName(proto::SetName {
        name: "Base Camp".to_string(),
        short_name: Some("BC".to_string()),
    }));
    accepted(helper.answer(id));
    let id = helper.send(Command::GetIdentity);
    let FromHelper::Identity(reply) = helper.answer(id) else {
        panic!()
    };
    assert_eq!(reply.identity.name, "Base Camp");
    assert_eq!(reply.identity.short_name.as_deref(), Some("BC"));

    let id = helper.send(Command::SetPosition(proto::Position {
        lat: 40.5,
        lon: -111.25,
        alt_m: Some(1500),
        precision_m: None,
        at: Some(1_700_000_000),
    }));
    accepted(helper.answer(id));

    let admin: Vec<pb::AdminMessage> = radio
        .packets()
        .into_iter()
        .filter_map(|packet| match packet.payload_variant {
            Some(pb::mesh_packet::PayloadVariant::Decoded(data))
                if data.portnum == pb::PortNum::AdminApp as i32 && packet.to == ME =>
            {
                Some(prost::Message::decode(data.payload.as_slice()).unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(admin.len(), 2);
    let Some(pb::admin_message::PayloadVariant::SetOwner(user)) = &admin[0].payload_variant else {
        panic!("{admin:?}")
    };
    assert_eq!((user.long_name.as_str(), user.short_name.as_str()), ("Base Camp", "BC"));
    let Some(pb::admin_message::PayloadVariant::SetFixedPosition(position)) = &admin[1].payload_variant else {
        panic!("{admin:?}")
    };
    assert_eq!(position.latitude_i, Some(405_000_000));
    assert_eq!(position.longitude_i, Some(-1_112_500_000));
}

#[test]
fn reconnects_after_the_link_drops() {
    let radio = FakeRadio::new(FakeConfig::standard());
    // A backoff long enough that the send below meets the link still down.
    let mut helper = Helper::ready_with(
        &radio,
        Options {
            backoff_min: Duration::from_millis(400),
            ..options()
        },
    );
    radio.drop_link();
    let FromHelper::Link(down) = helper.wait_for(|line| matches!(line, FromHelper::Link(_))) else {
        unreachable!()
    };
    assert!(!down.up);
    assert!(down.reason.is_some());
    // A send while down is refused at once.
    let id = helper.send(direct(ALICE, "while down", true));
    let answer = helper.answer(id);
    assert_eq!(error_code(answer), ErrorCode::NotConnected);
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));
    assert_eq!(radio.connections(), 2);
    assert_eq!(radio.handshakes(), 2);
    // And works again.
    let id = helper.send(direct(ALICE, "after", true));
    accepted(helper.answer(id));
    assert_eq!(helper.delivery(id).outcome, Outcome::Delivered);
}

#[test]
fn radio_restart_asks_for_configuration_again() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    assert!(radio.inject(pb::FromRadio {
        id: 0,
        payload_variant: Some(pb::from_radio::PayloadVariant::Rebooted(true)),
    }));
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if !link.up));
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));
    assert_eq!(radio.handshakes(), 2);
    assert_eq!(radio.connections(), 1);
}

#[test]
fn corrupt_bytes_from_the_radio_are_survived() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    assert!(radio.inject_bytes(b"DEBUG | some log text\r\n"));
    assert!(radio.inject_bytes(&[0x94, 0xC3, 0x7F, 0xFF, 0x94, 0xC3, 0x00, 0x03, 0xFF, 0xFF, 0xFF]));
    assert!(radio.inject_packet(fake::text_from(ALICE, ME, 0, "still here")));
    assert_eq!(helper.message().text, "still here");
}

#[test]
fn a_radio_that_stops_answering_is_a_lost_link() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready_with(
        &radio,
        Options {
            heartbeat: Duration::from_millis(100),
            silence: Duration::from_millis(500),
            ..options()
        },
    );
    // Its heartbeats are answered first, so its silence counts.
    thread::sleep(Duration::from_millis(250));
    radio.set_mute(true);
    let FromHelper::Link(down) = helper.wait_for(|line| matches!(line, FromHelper::Link(_))) else {
        unreachable!()
    };
    assert!(!down.up);
    assert_eq!(down.reason.as_deref(), Some("the radio stopped answering"));
    radio.set_mute(false);
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));
}

#[test]
fn heartbeats_go_to_the_radio() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let _helper = Helper::ready(&radio);
    let deadline = Instant::now() + WAIT;
    loop {
        let beats = radio
            .received()
            .iter()
            .filter(|msg| matches!(msg.payload_variant, Some(pb::to_radio::PayloadVariant::Heartbeat(_))))
            .count();
        if beats >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "no heartbeats");
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn serial_style_link_with_wake_bytes() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::start(radio.serial_connector(), options());
    helper.hello();
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));
    assert!(radio.inject_packet(fake::text_from(ALICE, u32::MAX, 0, "over serial")));
    let message = helper.message();
    assert_eq!(message.channel, Some(ChannelRef::Index(0)));
    let id = helper.send(direct(ALICE, "back", true));
    accepted(helper.answer(id));
    assert_eq!(helper.delivery(id).outcome, Outcome::Delivered);
}

#[test]
fn events_wait_for_hello() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::tcp(&radio);
    // Let the link come up with no hello yet: nothing is written.
    let deadline = Instant::now() + WAIT;
    while radio.handshakes() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(200));
    assert!(helper.lines.try_recv().is_err(), "a line before hello");
    let hello = helper.hello();
    assert!(hello.identity.is_some(), "the link was up by the hello");
    // The held link event follows the hello.
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if link.up));
}

#[test]
fn version_mismatch_ends_the_helper() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::tcp(&radio);
    let id = helper.send(Command::Hello(proto::ClientHello {
        protocol: 9,
        min_protocol: 7,
        client: "mr-moqui".to_string(),
        client_version: "future".to_string(),
    }));
    assert_eq!(error_code(helper.answer(id)), ErrorCode::Version);
    assert_eq!(helper.join(), Exit::Version);
}

#[test]
fn stdin_closed_ends_the_helper_and_lets_the_radio_go() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    helper.close_stdin();
    assert_eq!(helper.join(), Exit::Done);
    let deadline = Instant::now() + WAIT;
    while !radio.received().iter().any(|msg| {
        matches!(
            msg.payload_variant,
            Some(pb::to_radio::PayloadVariant::Disconnect(true))
        )
    }) {
        assert!(Instant::now() < deadline, "no disconnect sent");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn shutdown_ends_the_helper() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    let id = helper.send(Command::Shutdown);
    accepted(helper.answer(id));
    assert_eq!(helper.join(), Exit::Done);
}

#[test]
fn no_radio_still_answers() {
    // A port nothing listens on: the link stays down, the helper answers.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut helper = Helper::start(Arc::new(TcpConnector::parse(&addr.to_string()).unwrap()), options());
    let hello = helper.hello();
    assert!(hello.identity.is_none());
    helper.wait_for(|line| matches!(line, FromHelper::Link(link) if !link.up));
    let id = helper.send(Command::GetStatus);
    let FromHelper::Status(status) = helper.answer(id) else {
        panic!()
    };
    assert!(!status.connected);
    let id = helper.send(Command::GetIdentity);
    assert_eq!(error_code(helper.answer(id)), ErrorCode::NotConnected);
    helper.close_stdin();
    assert_eq!(helper.join(), Exit::Done);
}

/// The built binary: started as mr-moqui starts it, it answers hello and exits when its standard input closes.
#[test]
fn binary_exits_when_stdin_closes() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let addr = radio.listen_tcp().unwrap();
    let mut child = Process::new(env!("CARGO_BIN_EXE_moqui-gpl-helper"))
        .args(["meshtastic", "--tcp", &addr.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let hello = Request::new(1, Command::Hello(proto::ClientHello::new("mr-moqui", "test")))
        .encode()
        .unwrap();
    writeln!(stdin, "{hello}").unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(
        matches!(FromHelper::decode(&line).unwrap(), FromHelper::Hello(_)),
        "{line}"
    );
    drop(stdin);
    let deadline = Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the helper did not exit");
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "{status:?}");
    let mut log = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut log).unwrap();
    assert!(log.contains("standard input closed"), "{log}");
}

#[test]
fn binary_refuses_bad_arguments() {
    let output = Process::new(env!("CARGO_BIN_EXE_moqui-gpl-helper"))
        .args(["meshtastic"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--serial"));
}

fn link_line(helper: &mut Helper) -> proto::LinkState {
    match helper.wait_for(|line| matches!(line, FromHelper::Link(_))) {
        FromHelper::Link(link) => link,
        _ => unreachable!(),
    }
}

fn contacts(helper: &mut Helper) -> Vec<proto::Contact> {
    let id = helper.send(Command::ListContacts);
    match helper.answer(id) {
        FromHelper::Contacts(contacts) => contacts.contacts,
        other => panic!("{other:?}"),
    }
}

/// A serial port is exclusive and has no shutdown: after a radio goes silent, the helper must stop its reader and
/// drop the port, or every reconnect finds it busy.
#[cfg(unix)]
#[test]
fn serial_style_reconnect_after_silence() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::start(
        radio.exclusive_connector(),
        Options {
            heartbeat: Duration::from_millis(100),
            silence: Duration::from_millis(500),
            ..options()
        },
    );
    helper.hello();
    assert!(link_line(&mut helper).up);
    thread::sleep(Duration::from_millis(250));
    radio.set_mute(true);
    let down = link_line(&mut helper);
    assert_eq!(down.reason.as_deref(), Some("the radio stopped answering"));
    radio.set_mute(false);
    assert!(link_line(&mut helper).up);
    assert!(radio.connections() >= 2);
}

#[cfg(unix)]
#[test]
fn serial_style_reconnect_after_handshake_timeout() {
    let radio = FakeRadio::new(FakeConfig::standard());
    radio.set_mute(true);
    let mut helper = Helper::start(
        radio.exclusive_connector(),
        Options {
            handshake_timeout: Duration::from_millis(300),
            ..options()
        },
    );
    helper.hello();
    let down = link_line(&mut helper);
    assert!(!down.up);
    assert_eq!(
        down.reason.as_deref(),
        Some("the radio did not finish sending its configuration in time")
    );
    radio.set_mute(false);
    assert!(link_line(&mut helper).up);
}

/// A node info packet heard over the mesh is unauthenticated: its key never replaces the one the radio's own node
/// list gave, never pins a direct message, and a first-seen one is not reported.
#[test]
fn mesh_node_info_keys_are_not_taken() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready(&radio);
    let node_info = |from: u32, key: Vec<u8>| pb::MeshPacket {
        from,
        to: u32::MAX,
        id: 0x7777_0000 ^ from,
        payload_variant: Some(pb::mesh_packet::PayloadVariant::Decoded(pb::Data {
            portnum: pb::PortNum::NodeinfoApp as i32,
            payload: prost::Message::encode_to_vec(&pb::User {
                id: format!("!{from:08x}"),
                long_name: "Not Alice".to_string(),
                short_name: "NA".to_string(),
                public_key: key,
                ..pb::User::default()
            }),
            ..pb::Data::default()
        })),
        ..pb::MeshPacket::default()
    };
    let attacker_key = fake::test_key(0x66);
    assert!(radio.inject_packet(node_info(ALICE, attacker_key.clone())));
    let FromHelper::Node(node) = helper.wait_for(|line| matches!(line, FromHelper::Node(_))) else {
        unreachable!()
    };
    assert_eq!(node.address, "!11112222");
    assert_eq!(
        node.public_key,
        Some(hex(&fake::test_key(0x30))),
        "the radio's key stays"
    );
    let id = helper.send(direct(ALICE, "who are you", false));
    let took = accepted(helper.answer(id));
    let packet = radio
        .packets()
        .into_iter()
        .find(|packet| Some(packet.id) == took.packet_id)
        .unwrap();
    assert_eq!(packet.public_key, fake::test_key(0x30), "pinned to the radio's key");

    // A node first heard this way: named, but no key reported.
    assert!(radio.inject_packet(node_info(0x5555_6666, attacker_key.clone())));
    let FromHelper::Node(node) = helper.wait_for(|line| matches!(line, FromHelper::Node(_))) else {
        unreachable!()
    };
    assert_eq!(node.address, "!55556666");
    assert_eq!(node.public_key, None);
    let output = helper.all_output();
    assert!(!output.contains(&hex(&attacker_key)));

    // The key a PKC message was decrypted with is the sender's: the keyless repeater gains it.
    let mut packet = fake::text_from(REPEATER, ME, 0, "keyed now");
    packet.pki_encrypted = true;
    packet.public_key = fake::test_key(0x50);
    assert!(radio.inject_packet(packet));
    assert!(helper.message().pkc);
    let FromHelper::Node(node) = helper.wait_for(|line| matches!(line, FromHelper::Node(_))) else {
        unreachable!()
    };
    assert_eq!(node.address, "!33334444");
    assert_eq!(node.public_key, Some(hex(&fake::test_key(0x50))));
    let repeater = contacts(&mut helper)
        .into_iter()
        .find(|contact| contact.address == "!33334444")
        .unwrap();
    assert_eq!(repeater.public_key, Some(hex(&fake::test_key(0x50))));
}

/// The backoff grows while the link keeps dropping right after it comes up (another client taking the radio over
/// TCP), and starts again once the link has stayed up.
#[test]
fn backoff_resets_only_after_a_stable_link() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready_with(
        &radio,
        Options {
            backoff_min: Duration::from_millis(200),
            backoff_max: Duration::from_secs(5),
            stable: Duration::from_secs(1),
            ..options()
        },
    );
    let bounce = |helper: &mut Helper| {
        radio.drop_link();
        assert!(!link_line(helper).up);
        let start = Instant::now();
        assert!(link_line(helper).up);
        start.elapsed()
    };
    let first = bounce(&mut helper);
    assert!(first >= Duration::from_millis(190), "{first:?}");
    let second = bounce(&mut helper);
    assert!(second >= Duration::from_millis(390), "{second:?}");
    // Up past `stable`: the next wait is back to the first (200 ms), not 800 ms.
    thread::sleep(Duration::from_millis(1300));
    let third = bounce(&mut helper);
    assert!(third < Duration::from_millis(700), "{third:?}");
}

/// After a reconnect the helper knows only what the radio now says: here another radio on the same port.
#[test]
fn a_reconnect_forgets_the_radio_before() {
    let radio = FakeRadio::new(FakeConfig::standard());
    let mut helper = Helper::ready_with(
        &radio,
        Options {
            backoff_min: Duration::from_millis(100),
            ..options()
        },
    );
    assert_eq!(contacts(&mut helper).len(), 2);
    let mut other = FakeConfig::standard();
    other.my_num = 0x0f0f_0f0f;
    other.long_name = "Spare Radio".to_string();
    other.public_key = fake::test_key(0x77);
    other.nodes.clear();
    radio.set_config(other);
    radio.drop_link();
    assert!(!link_line(&mut helper).up);
    let up = link_line(&mut helper);
    let identity = up.identity.unwrap();
    assert_eq!(identity.address, "!0f0f0f0f");
    assert_eq!(identity.public_key, Some(hex(&fake::test_key(0x77))));
    assert!(contacts(&mut helper).is_empty(), "no node of the radio before");
}

/// A send taken as accepted because its queue status was late, then refused: its delivery says so.
#[test]
fn late_refusal_is_the_delivery() {
    let mut config = FakeConfig::standard();
    config.queue_status = false;
    config.ack = AckMode::Silent;
    let radio = FakeRadio::new(config);
    let mut helper = Helper::ready(&radio);
    let id = helper.send(direct(ALICE, "late", true));
    let took = accepted(helper.answer(id));
    assert!(radio.inject(pb::FromRadio {
        id: 0,
        payload_variant: Some(pb::from_radio::PayloadVariant::QueueStatus(pb::QueueStatus {
            res: pb::routing::Error::PkiSendFailPublicKey as i32,
            free: 15,
            maxlen: 16,
            mesh_packet_id: took.packet_id.unwrap(),
        })),
    }));
    let delivery = helper.delivery(id);
    assert_eq!(delivery.outcome, Outcome::Failed);
    assert_eq!(
        delivery.reason.as_deref(),
        Some("refused by the radio: PKI_SEND_FAIL_PUBLIC_KEY")
    );
}
