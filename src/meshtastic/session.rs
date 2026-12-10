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

//! The helper's loop: one thread reads mr-moqui's lines from standard input, one per connection reads the radio,
//! and this loop owns everything else (the radio's writer, what it knows, the sends in flight, the timers), so no
//! state is shared. Its events come through one bounded channel: a radio that floods blocks its reader, never grows
//! a queue.
//!
//! - **Connection.** Connect, wake a serial radio, ask for its configuration (`want_config_id` with a random nonce),
//!   and the link is up when `config_complete_id` answers with that nonce. A lost link, a handshake over its time or
//!   a radio silent past `silence` is a link down: mr-moqui is told once, and the helper reconnects with backoff.
//!   Silence counts only on a radio that answers heartbeats (firmware without them ignores the heartbeat, and a
//!   quiet mesh would look like a lost link).
//! - **Sends.** A send is written with an id of ours; the radio's queue status for that id says whether it took it
//!   (`accepted`, or an `error`). A send with `want_ack` then waits for its routing answer: the recipient's
//!   acknowledgement (`delivered`), our radio's implicit one (a neighbour was heard passing it on: `relayed` if no
//!   more comes in time), or a NAK with its reason (`failed`).
//! - **Ending.** Standard input closed or `shutdown`: the radio is told this client is going, and the loop ends.

use std::collections::hash_map::RandomState;
use std::collections::VecDeque;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufReader, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use meshtastic::protobufs as pb;
use moqui_mesh::helper::proto::{self, Command, ErrorCode, FromHelper, ReadLine, Request};
use prost::Message;
use zeroize::Zeroize;

use super::framing;
use super::link::{self, Connector};
use super::radio::{self, Effect, Radio};
use super::{Exit, Options};
use crate::log::cut;
use crate::{debug, error, info, warn};

/// The events waiting for the loop; a full channel blocks the reader that sends.
const CHANNEL_DEPTH: usize = 256;
/// The events held before mr-moqui's hello; past it the oldest go.
const MAX_HELD: usize = 1024;
/// The most bytes of a link's reason on the line.
const MAX_REASON: usize = 200;
/// The longest the loop sleeps between looks at its timers.
const MAX_SLEEP: Duration = Duration::from_secs(1);
/// The firmware's special nonces (config only, nodes only), never ours.
const SPECIAL_NONCES: [u32; 2] = [69420, 69421];
const HELPER_NAME: &str = "moqui-gpl-helper meshtastic";

/// Control leaves the loop with the reason it ended.
type Flow = Result<(), Exit>;

type Closer = Box<dyn FnOnce() + Send>;

enum Event {
    Input(ReadLine),
    InputClosed,
    Connected {
        generation: u64,
        writer: Box<dyn Write + Send>,
        closer: Option<Closer>,
    },
    ConnectFailed {
        generation: u64,
        reason: String,
    },
    Frame {
        generation: u64,
        msg: Box<pb::FromRadio>,
    },
    Down {
        generation: u64,
        reason: String,
    },
}

enum Phase {
    /// Waiting to connect again.
    Waiting {
        at: Instant,
    },
    Connecting,
    Handshaking {
        nonce: u32,
        deadline: Instant,
    },
    Ready,
}

/// The open link's writing half.
struct Active {
    writer: Box<dyn Write + Send>,
    closer: Option<Closer>,
}

/// A change to our own radio that takes effect in what we know once the radio takes it.
enum Change {
    Name {
        long_name: String,
        short_name: Option<String>,
    },
}

/// A packet we wrote, until its queue status and, with `want_ack`, its routing answer.
struct Pending {
    packet_id: u32,
    request_id: u64,
    to: u32,
    want_ack: bool,
    accepted: bool,
    /// Before acceptance, when to stop waiting for the queue status; after, for the acknowledgement.
    deadline: Instant,
    /// Our radio heard a neighbour pass it on.
    relayed: bool,
    /// A final answer that came before the queue status.
    outcome: Option<(proto::Outcome, Option<String>)>,
    change: Option<Change>,
}

/// Lines to mr-moqui; events wait until its hello is answered.
struct Output {
    writer: Box<dyn Write + Send>,
    hello_done: bool,
    held: VecDeque<FromHelper>,
    held_dropped: u64,
}

impl Output {
    fn answer(&mut self, line: FromHelper) -> Flow {
        self.write(&line)
    }

    fn error(&mut self, id: u64, code: ErrorCode, message: &str) -> Flow {
        self.write(&FromHelper::error(Some(id), code, message))
    }

    fn event(&mut self, line: FromHelper) -> Flow {
        if self.hello_done {
            return self.write(&line);
        }
        if self.held.len() >= MAX_HELD {
            self.held.pop_front();
            self.held_dropped += 1;
        }
        self.held.push_back(line);
        Ok(())
    }

    fn release(&mut self) -> Flow {
        self.hello_done = true;
        if self.held_dropped > 0 {
            warn!(
                "{} events dropped while waiting for mr-moqui's hello",
                self.held_dropped
            );
            self.held_dropped = 0;
        }
        while let Some(line) = self.held.pop_front() {
            self.write(&line)?;
        }
        Ok(())
    }

    fn write(&mut self, line: &FromHelper) -> Flow {
        match line.encode() {
            Ok(text) => proto::write_line(&mut self.writer, &text).map_err(|_| Exit::OutputClosed),
            Err(err) => {
                error!("a {} line was not written: {err}", line.type_name());
                Ok(())
            }
        }
    }
}

pub(super) struct Session {
    options: Options,
    connector: Arc<dyn Connector>,
    tx: SyncSender<Event>,
    rx: Receiver<Event>,
    out: Output,
    radio: Radio,
    generation: u64,
    phase: Phase,
    active: Option<Active>,
    backoff: Duration,
    /// What mr-moqui was last told of the link: up, down, or nothing yet.
    told_up: Option<bool>,
    last_rx: Instant,
    next_heartbeat: Instant,
    /// The radio's free transmit slots, from its last queue status.
    queue_free: Option<u32>,
    /// Whether this link's radio answers heartbeats, so its silence means something.
    heartbeats_answered: bool,
    /// When the link last came up, until it has stayed up long enough (`Options::stable`) to reset the backoff.
    up_since: Option<Instant>,
    next_id: u32,
    pending: Vec<Pending>,
}

impl Session {
    pub(super) fn new(connector: Arc<dyn Connector>, options: Options, output: Box<dyn Write + Send>) -> Session {
        let (tx, rx) = mpsc::sync_channel(CHANNEL_DEPTH);
        let now = Instant::now();
        Session {
            backoff: options.backoff_min,
            options,
            connector,
            tx,
            rx,
            out: Output {
                writer: output,
                hello_done: false,
                held: VecDeque::new(),
                held_dropped: 0,
            },
            radio: Radio::default(),
            generation: 0,
            phase: Phase::Connecting,
            active: None,
            told_up: None,
            last_rx: now,
            next_heartbeat: now,
            queue_free: None,
            heartbeats_answered: false,
            up_since: None,
            next_id: random_u32(),
            pending: Vec::new(),
        }
    }

    pub(super) fn run(mut self, input: Box<dyn Read + Send>) -> Exit {
        spawn_input(input, self.tx.clone());
        info!("starting on {}", self.connector.describe());
        self.connect();
        let exit = loop {
            if let Err(exit) = self.step() {
                break exit;
            }
        };
        // Tell the radio this client is going, unless the reason is that its link already failed.
        self.close_link(true);
        info!("ending ({exit:?})");
        exit
    }

    fn step(&mut self) -> Flow {
        let now = Instant::now();
        let wait = self.next_wake(now).saturating_duration_since(now);
        match self.rx.recv_timeout(wait) {
            Ok(event) => self.handle(event)?,
            Err(RecvTimeoutError::Timeout) => {}
            // The session holds a sender, so the channel never closes while it runs.
            Err(RecvTimeoutError::Disconnected) => return Err(Exit::Done),
        }
        self.tick(Instant::now())
    }

    fn next_wake(&self, now: Instant) -> Instant {
        let mut wake = now + MAX_SLEEP;
        match self.phase {
            Phase::Waiting { at } => wake = wake.min(at),
            Phase::Handshaking { deadline, .. } => wake = wake.min(deadline),
            Phase::Ready => {
                wake = wake.min(self.next_heartbeat);
                if let Some(since) = self.up_since {
                    wake = wake.min(since + self.options.stable);
                }
            }
            Phase::Connecting => {}
        }
        for pending in &self.pending {
            wake = wake.min(pending.deadline);
        }
        wake
    }

    // ---- Events ----

    fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::Input(line) => self.line(line),
            Event::InputClosed => {
                info!("standard input closed");
                Err(Exit::Done)
            }
            Event::Connected {
                generation,
                writer,
                closer,
            } => {
                if generation != self.generation {
                    if let Some(closer) = closer {
                        closer();
                    }
                    return Ok(());
                }
                self.active = Some(Active { writer, closer });
                self.last_rx = Instant::now();
                self.start_handshake()
            }
            Event::ConnectFailed { generation, reason } if generation == self.generation => self.down(&reason),
            Event::Frame { generation, msg } if generation == self.generation => {
                self.last_rx = Instant::now();
                let ready = matches!(self.phase, Phase::Ready);
                let effects = self.radio.apply(*msg, ready, unix_now());
                for effect in effects {
                    self.effect(effect)?;
                }
                Ok(())
            }
            Event::Down { generation, reason } if generation == self.generation => self.down(&reason),
            // From a link given up already.
            Event::Frame { mut msg, .. } => {
                radio::scrub(&mut msg);
                Ok(())
            }
            Event::ConnectFailed { .. } | Event::Down { .. } => Ok(()),
        }
    }

    fn effect(&mut self, effect: Effect) -> Flow {
        match effect {
            Effect::Event(line) => self.out.event(line),
            Effect::ConfigComplete(nonce) => match self.phase {
                Phase::Handshaking { nonce: ours, .. } if ours == nonce => self.link_up(),
                _ => {
                    debug!("a configuration end for another client passed over");
                    Ok(())
                }
            },
            Effect::Queue {
                res,
                free,
                mesh_packet_id,
            } => {
                self.queue_free = Some(free);
                if mesh_packet_id == 0 {
                    // The answer to a heartbeat (or news of free room).
                    self.heartbeats_answered = true;
                } else {
                    self.queue_status(mesh_packet_id, res)?;
                }
                Ok(())
            }
            Effect::Routing {
                request_id,
                from,
                error,
            } => self.routing(request_id, from, error),
            Effect::Rebooted => {
                info!("the radio restarted; asking for its configuration again");
                self.tell_down("the radio restarted")?;
                self.start_handshake()
            }
        }
    }

    fn link_up(&mut self) -> Flow {
        let now = Instant::now();
        self.phase = Phase::Ready;
        // The backoff resets only once the link has stayed up (`tick`): a radio another client keeps taking over TCP
        // would otherwise be fought for every second.
        self.up_since = Some(now);
        self.next_heartbeat = now + self.options.heartbeat;
        let identity = self.radio.identity();
        info!(
            "link up: node {}, firmware {}, {} nodes, {} channels",
            identity
                .as_ref()
                .map_or("unknown", |identity| identity.address.as_str()),
            self.radio.firmware.as_deref().unwrap_or("unknown"),
            self.radio.nodes.len(),
            self.radio.channels.len()
        );
        self.told_up = Some(true);
        self.out.event(FromHelper::Link(proto::LinkState {
            up: true,
            reason: None,
            identity,
        }))
    }

    fn start_handshake(&mut self) -> Flow {
        // What we knew is of the radio before: it may have been reset, or be another radio on the same port.
        self.radio = Radio::default();
        let nonce = loop {
            let nonce = random_u32();
            if nonce != 0 && !SPECIAL_NONCES.contains(&nonce) {
                break nonce;
            }
        };
        self.phase = Phase::Handshaking {
            nonce,
            deadline: Instant::now() + self.options.handshake_timeout,
        };
        self.write_radio(&radio::want_config(nonce))?;
        Ok(())
    }

    /// Tells mr-moqui the link is down, once for each time it was up (and once before it first came up).
    fn tell_down(&mut self, reason: &str) -> Flow {
        if self.told_up == Some(false) {
            debug!("link still down: {reason}");
            return Ok(());
        }
        warn!("link down: {reason}");
        self.told_up = Some(false);
        self.out.event(FromHelper::Link(proto::LinkState {
            up: false,
            reason: Some(cut(reason, MAX_REASON)),
            identity: None,
        }))
    }

    /// The link is lost: close it, answer the sends the radio never took, and connect again after the backoff.
    fn down(&mut self, reason: &str) -> Flow {
        self.close_link(false);
        self.tell_down(reason)?;
        let unanswered: Vec<Pending> = self.pending.extract_if(.., |pending| !pending.accepted).collect();
        for pending in unanswered {
            self.out.error(
                pending.request_id,
                ErrorCode::NotConnected,
                "the link to the radio was lost",
            )?;
        }
        self.queue_free = None;
        self.heartbeats_answered = false;
        self.up_since = None;
        self.phase = Phase::Waiting {
            at: Instant::now() + self.backoff,
        };
        self.backoff = (self.backoff * 2).min(self.options.backoff_max);
        Ok(())
    }

    fn connect(&mut self) {
        self.generation += 1;
        self.phase = Phase::Connecting;
        spawn_link(self.connector.clone(), self.generation, self.tx.clone());
    }

    fn close_link(&mut self, say_goodbye: bool) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        if say_goodbye {
            if let Some(frame) = encode(&radio::disconnect()) {
                let _ = active.writer.write_all(&frame).and_then(|()| active.writer.flush());
            }
        }
        if let Some(closer) = active.closer.take() {
            closer();
        }
    }

    /// Writes to the radio; a failed write is the link lost, and `Err` only when mr-moqui's side is gone too.
    fn write_radio(&mut self, msg: &pb::ToRadio) -> Result<bool, Exit> {
        let Some(frame) = encode(msg) else {
            error!("a packet for the radio was over the frame limit and not sent");
            return Ok(false);
        };
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        match active.writer.write_all(&frame).and_then(|()| active.writer.flush()) {
            Ok(()) => Ok(true),
            Err(err) => {
                self.down(&format!("writing to the radio failed: {err}"))?;
                Ok(false)
            }
        }
    }

    fn tick(&mut self, now: Instant) -> Flow {
        match self.phase {
            Phase::Waiting { at } if now >= at => self.connect(),
            Phase::Handshaking { deadline, .. } if now >= deadline => {
                return self.down("the radio did not finish sending its configuration in time");
            }
            _ => {}
        }
        if matches!(self.phase, Phase::Ready)
            && self.heartbeats_answered
            && now.saturating_duration_since(self.last_rx) > self.options.silence
        {
            return self.down("the radio stopped answering");
        }
        if matches!(self.phase, Phase::Ready)
            && self
                .up_since
                .is_some_and(|since| now.saturating_duration_since(since) >= self.options.stable)
        {
            self.up_since = None;
            self.backoff = self.options.backoff_min;
        }
        if matches!(self.phase, Phase::Ready) && now >= self.next_heartbeat {
            self.next_heartbeat = now + self.options.heartbeat;
            self.write_radio(&radio::heartbeat())?;
        }
        // Sends whose queue status never came (older firmware) are taken as accepted; sends whose acknowledgement
        // never came are decided.
        let mut index = 0;
        while index < self.pending.len() {
            if now < self.pending[index].deadline {
                index += 1;
            } else if !self.pending[index].accepted {
                debug!(
                    "no queue status for packet {:#010x}; taken as accepted",
                    self.pending[index].packet_id
                );
                if !self.accept(index)? {
                    index += 1;
                }
            } else {
                let outcome = if self.pending[index].relayed {
                    (proto::Outcome::Relayed, None)
                } else {
                    (proto::Outcome::Failed, Some("no acknowledgement in time".to_string()))
                };
                self.finish(index, outcome)?;
            }
        }
        Ok(())
    }

    // ---- Sends ----

    /// The radio took the send at `index`: `accepted`, then either done or waiting for its acknowledgement. True
    /// when the entry left the list.
    fn accept(&mut self, index: usize) -> Result<bool, Exit> {
        let now = Instant::now();
        let pending = &mut self.pending[index];
        let (request_id, packet_id) = (pending.request_id, pending.packet_id);
        let change = pending.change.take();
        pending.accepted = true;
        pending.deadline = now + self.options.ack_timeout;
        let early = pending.outcome.take();
        let want_ack = pending.want_ack;
        if let Some(Change::Name { long_name, short_name }) = change {
            self.radio.set_own_names(&long_name, short_name.as_deref());
        }
        self.out.answer(FromHelper::Accepted(proto::Accepted {
            id: request_id,
            packet_id: Some(packet_id),
        }))?;
        if !want_ack {
            self.pending.remove(index);
            return Ok(true);
        }
        if let Some(outcome) = early {
            self.finish(index, outcome)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn finish(&mut self, index: usize, (outcome, reason): (proto::Outcome, Option<String>)) -> Flow {
        let pending = self.pending.remove(index);
        debug!("packet {:#010x}: {outcome}", pending.packet_id);
        self.out.answer(FromHelper::Delivery(proto::Delivery {
            id: pending.request_id,
            outcome,
            reason,
        }))
    }

    fn queue_status(&mut self, packet_id: u32, res: i32) -> Flow {
        let Some(index) = self.pending.iter().position(|pending| pending.packet_id == packet_id) else {
            if res != 0 {
                warn!("the radio refused packet {packet_id:#010x} after its send was answered (code {res})");
            }
            return Ok(());
        };
        // The code is the router's: a routing error (TOO_LARGE, PKI_SEND_FAIL_PUBLIC_KEY, ...) or one of its own
        // (32 to 35, which share numbers with routing errors).
        let name = radio::routing_error_name(res);
        if self.pending[index].accepted {
            // Taken as accepted when its queue status was late: a refusal now is its outcome.
            if res != 0 {
                return self.finish(
                    index,
                    (proto::Outcome::Failed, Some(format!("refused by the radio: {name}"))),
                );
            }
            return Ok(());
        }
        if res == 0 {
            self.accept(index)?;
            return Ok(());
        }
        let pending = self.pending.remove(index);
        let code = if res == pb::routing::Error::TooLarge as i32 {
            ErrorCode::TooLong
        } else {
            ErrorCode::Refused
        };
        self.out.error(
            pending.request_id,
            code,
            &format!("the radio refused the packet: code {res} ({name})"),
        )
    }

    fn routing(&mut self, request_id: u32, from: u32, error: i32) -> Flow {
        let Some(index) = self.pending.iter().position(|pending| pending.packet_id == request_id) else {
            return Ok(());
        };
        let pending = &mut self.pending[index];
        if !pending.want_ack {
            return Ok(());
        }
        let outcome = if error != 0 {
            let reason = Some(radio::routing_error_name(error));
            if pending.relayed {
                Some((proto::Outcome::Relayed, reason))
            } else {
                Some((proto::Outcome::Failed, reason))
            }
        } else if from == pending.to {
            Some((proto::Outcome::Delivered, None))
        } else {
            // Our radio heard a neighbour pass it on (an implicit acknowledgement, from our own number).
            pending.relayed = true;
            None
        };
        match outcome {
            Some(outcome) if pending.accepted => self.finish(index, outcome),
            Some(outcome) => {
                pending.outcome = Some(outcome);
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn next_packet_id(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1);
        if self.next_id == 0 {
            self.next_id = 1;
        }
        self.next_id
    }

    /// Whether a send may go now; an error answered when not.
    fn may_send(&mut self, id: u64, want_ack: bool, text: Option<&str>) -> Result<bool, Exit> {
        if !matches!(self.phase, Phase::Ready) {
            self.out
                .error(id, ErrorCode::NotConnected, "the radio is not connected")?;
            return Ok(false);
        }
        if let Some(text) = text {
            if text.is_empty() {
                self.out.error(id, ErrorCode::BadRequest, "the text is empty")?;
                return Ok(false);
            }
            if text.len() > radio::TEXT_MAX {
                self.out.error(
                    id,
                    ErrorCode::TooLong,
                    &format!("the text is over {} bytes", radio::TEXT_MAX),
                )?;
                return Ok(false);
            }
        }
        if self.queue_free == Some(0) {
            self.out
                .error(id, ErrorCode::Busy, "the radio's transmit queue is full")?;
            return Ok(false);
        }
        if want_ack && self.pending.iter().filter(|pending| pending.want_ack).count() >= radio::IN_FLIGHT {
            self.out.error(
                id,
                ErrorCode::Busy,
                &format!("{} sends are waiting for acknowledgements", radio::IN_FLIGHT),
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Writes a packet and keeps it until the radio's queue status answers it.
    fn send(&mut self, request_id: u64, msg: pb::ToRadio, to: u32, want_ack: bool, change: Option<Change>) -> Flow {
        let packet_id = match &msg.payload_variant {
            Some(pb::to_radio::PayloadVariant::Packet(packet)) => packet.id,
            _ => 0,
        };
        if !self.write_radio(&msg)? {
            return self
                .out
                .error(request_id, ErrorCode::NotConnected, "the radio is not connected");
        }
        self.pending.push(Pending {
            packet_id,
            request_id,
            to,
            want_ack,
            accepted: false,
            deadline: Instant::now() + self.options.queue_wait,
            relayed: false,
            outcome: None,
            change,
        });
        Ok(())
    }

    // ---- Commands ----

    fn line(&mut self, line: ReadLine) -> Flow {
        match line {
            ReadLine::Line(text) => match Request::decode(&text) {
                Ok(request) => self.command(request),
                Err(err) => {
                    warn!("a line from mr-moqui was refused: {err}");
                    match err.request_id() {
                        Some(id) => self.out.error(id, ErrorCode::BadRequest, &err.to_string()),
                        None => Ok(()),
                    }
                }
            },
            ReadLine::TooLong(len) => {
                warn!("a line of {len} bytes from mr-moqui was over the limit and dropped");
                Ok(())
            }
            ReadLine::NotUtf8 => {
                warn!("a line from mr-moqui was not UTF-8 and dropped");
                Ok(())
            }
            ReadLine::Eof => Err(Exit::Done),
        }
    }

    fn command(&mut self, Request { id, command }: Request) -> Flow {
        if !self.out.hello_done && !matches!(command, Command::Hello(_)) {
            return self.out.error(id, ErrorCode::BadRequest, "the first command is hello");
        }
        match command {
            Command::Hello(hello) => self.hello(id, &hello),
            Command::GetIdentity => match self.radio.identity() {
                Some(identity) => self
                    .out
                    .answer(FromHelper::Identity(proto::IdentityReply { id, identity })),
                None => self
                    .out
                    .error(id, ErrorCode::NotConnected, "the radio has not said who it is yet"),
            },
            Command::SendDirect(send) => self.send_direct(id, send),
            Command::SendChannel(send) => self.send_channel(id, send),
            Command::SetName(set) => self.set_name(id, set),
            Command::SetPosition(position) => self.set_position(id, &position),
            Command::GetStatus => self.out.answer(FromHelper::Status(proto::Status {
                id,
                connected: matches!(self.phase, Phase::Ready),
                metrics: self.radio.own_metrics(),
                firmware: self.radio.firmware.clone(),
                region: self.radio.region.clone(),
                preset: self.radio.preset.clone(),
            })),
            Command::ListContacts => {
                for line in proto::contacts_lines(id, self.radio.contacts()) {
                    self.out.answer(line)?;
                }
                Ok(())
            }
            Command::ListChannels => {
                let mut channels = self.radio.channel_list();
                channels.truncate(proto::MAX_CHANNELS);
                self.out.answer(FromHelper::Channels(proto::Channels { id, channels }))
            }
            Command::Shutdown => {
                self.out
                    .answer(FromHelper::Accepted(proto::Accepted { id, packet_id: None }))?;
                info!("shutdown asked");
                Err(Exit::Done)
            }
            Command::Unknown { type_name, .. } => self.out.error(
                id,
                ErrorCode::Unsupported,
                &format!("no command {}", cut(&type_name, 64)),
            ),
        }
    }

    fn hello(&mut self, id: u64, hello: &proto::ClientHello) -> Flow {
        let ours = (proto::MIN_PROTOCOL_VERSION, proto::PROTOCOL_VERSION);
        let Some(version) = proto::negotiate(ours, (hello.min_protocol, hello.protocol)) else {
            self.out.error(
                id,
                ErrorCode::Version,
                &format!("this helper speaks protocol {} to {}", ours.0, ours.1),
            )?;
            error!(
                "mr-moqui speaks protocol {} to {}, this helper {} to {}",
                hello.min_protocol, hello.protocol, ours.0, ours.1
            );
            return Err(Exit::Version);
        };
        info!(
            "hello from {} {}, protocol {version}",
            cut(&hello.client, 40),
            cut(&hello.client_version, 40)
        );
        let ready = matches!(self.phase, Phase::Ready);
        self.out.answer(FromHelper::Hello(proto::HelperHello {
            id,
            protocol: version,
            helper: HELPER_NAME.to_string(),
            helper_version: env!("CARGO_PKG_VERSION").to_string(),
            network: radio::NETWORK.to_string(),
            identity: if ready { self.radio.identity() } else { None },
            limits: Some(proto::Limits {
                direct_text_max: Some(radio::TEXT_MAX as u32),
                channel_text_max: Some(radio::TEXT_MAX as u32),
                in_flight: Some(radio::IN_FLIGHT as u32),
            }),
        }))?;
        self.out.release()
    }

    fn send_direct(&mut self, id: u64, send: proto::SendDirect) -> Flow {
        if !self.may_send(id, send.want_ack, Some(&send.text))? {
            return Ok(());
        }
        let Some(to) = radio::parse_address(&send.to) else {
            return self
                .out
                .error(id, ErrorCode::UnknownNode, "not a node address (!xxxxxxxx)");
        };
        if to == radio::BROADCAST || to == 0 || Some(to) == self.radio.my_num {
            return self.out.error(id, ErrorCode::UnknownNode, "not another node's address");
        }
        let public_key = self.radio.key_of(to);
        let packet_id = self.next_packet_id();
        debug!(
            "send_direct {id}: packet {packet_id:#010x} to {}, {} bytes, PKC {}, ack {}",
            radio::address(to),
            send.text.len(),
            public_key.is_some(),
            send.want_ack
        );
        let msg = radio::text_packet(radio::TextSend {
            id: packet_id,
            to,
            channel: 0,
            text: &send.text,
            want_ack: send.want_ack,
            hop_limit: self.radio.hop_limit,
            public_key,
        });
        self.send(id, msg, to, send.want_ack, None)
    }

    fn send_channel(&mut self, id: u64, send: proto::SendChannel) -> Flow {
        if !self.may_send(id, false, Some(&send.text))? {
            return Ok(());
        }
        let Some(index) = self.radio.find_channel(&send.channel) else {
            return self
                .out
                .error(id, ErrorCode::UnknownChannel, "the radio has no such channel");
        };
        let packet_id = self.next_packet_id();
        debug!(
            "send_channel {id}: packet {packet_id:#010x} on channel {index}, {} bytes",
            send.text.len()
        );
        let msg = radio::text_packet(radio::TextSend {
            id: packet_id,
            to: radio::BROADCAST,
            channel: index,
            text: &send.text,
            want_ack: false,
            hop_limit: self.radio.hop_limit,
            public_key: None,
        });
        self.send(id, msg, radio::BROADCAST, false, None)
    }

    fn set_name(&mut self, id: u64, set: proto::SetName) -> Flow {
        if !self.may_send(id, false, None)? {
            return Ok(());
        }
        let Some(my_num) = self.radio.my_num else {
            return self
                .out
                .error(id, ErrorCode::NotConnected, "the radio has not said who it is yet");
        };
        if set.name.trim().is_empty() {
            return self.out.error(id, ErrorCode::BadRequest, "the name is empty");
        }
        let short_name = set.short_name.filter(|short| !short.trim().is_empty());
        let packet_id = self.next_packet_id();
        let msg = radio::admin_packet(packet_id, my_num, radio::set_owner(&set.name, short_name.as_deref()));
        let change = Change::Name {
            long_name: set.name,
            short_name,
        };
        self.send(id, msg, my_num, false, Some(change))
    }

    /// The radio's fixed position. `precision_m` is not sent: the radio blurs what it broadcasts by its own
    /// position channel settings.
    fn set_position(&mut self, id: u64, position: &proto::Position) -> Flow {
        if !self.may_send(id, false, None)? {
            return Ok(());
        }
        let Some(my_num) = self.radio.my_num else {
            return self
                .out
                .error(id, ErrorCode::NotConnected, "the radio has not said who it is yet");
        };
        let packet_id = self.next_packet_id();
        let msg = radio::admin_packet(packet_id, my_num, radio::set_fixed_position(position, unix_now()));
        self.send(id, msg, my_num, false, None)
    }
}

/// A frame's `FromRadio`, the frame zeroed after. Decoded from `Bytes` so prost slices the frame for each bytes
/// and string field instead of copying it through a temporary buffer it would free unzeroed; the decoded message's
/// own secrets are zeroed later ([`radio::scrub`]). Best effort: what an allocator held before is not reached.
fn decode_frame(frame: Vec<u8>) -> Result<pb::FromRadio, prost::DecodeError> {
    let frame = Bytes::from(frame);
    let decoded = pb::FromRadio::decode(frame.clone());
    // Every slice of it is gone once the decode returns, so it is ours alone again.
    if let Ok(mut owned) = frame.try_into_mut() {
        owned.as_mut().zeroize();
    }
    decoded
}

fn encode(msg: &pb::ToRadio) -> Option<Vec<u8>> {
    framing::encode(&msg.encode_to_vec())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A random number from the process's random hash keys and the clock: for nonces and the first packet id, which
/// need to differ between runs, not to be secret.
fn random_u32() -> u32 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos()),
    );
    hasher.finish() as u32
}

/// Standard input's reader: lines, bounded, until the end.
fn spawn_input(input: Box<dyn Read + Send>, tx: SyncSender<Event>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(input);
        loop {
            match proto::read_line(&mut reader) {
                Ok(ReadLine::Eof) | Err(_) => {
                    let _ = tx.send(Event::InputClosed);
                    return;
                }
                Ok(line) => {
                    if tx.send(Event::Input(line)).is_err() {
                        return;
                    }
                }
            }
        }
    });
}

/// Connects, wakes a serial radio, hands the writer to the loop, then reads frames until the link ends.
fn spawn_link(connector: Arc<dyn Connector>, generation: u64, tx: SyncSender<Event>) {
    thread::spawn(move || {
        let link = match connector.connect() {
            Ok(link) => link,
            Err(err) => {
                let _ = tx.send(Event::ConnectFailed {
                    generation,
                    reason: format!("cannot connect to {}: {err}", connector.describe()),
                });
                return;
            }
        };
        let link::Link {
            mut reader,
            mut writer,
            closer,
            wake,
        } = link;
        if wake {
            // A sleeping radio wakes on these, and a parser left mid-frame by an earlier client gets back to
            // looking for START1 (START2 is never START1).
            let woke = writer.write_all(&[framing::START2; 32]).and_then(|()| writer.flush());
            if let Err(err) = woke {
                let _ = tx.send(Event::ConnectFailed {
                    generation,
                    reason: format!("writing to the radio failed: {err}"),
                });
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        if tx
            .send(Event::Connected {
                generation,
                writer,
                closer,
            })
            .is_err()
        {
            return;
        }
        let mut decoder = framing::Decoder::new();
        let mut buf = [0u8; 1024];
        let reason = loop {
            let len = match link::read_some(&mut *reader, &mut buf) {
                Ok(None) => continue,
                Ok(Some(0)) => break "the radio closed the link".to_string(),
                Ok(Some(len)) => len,
                Err(err) => break format!("reading from the radio failed: {err}"),
            };
            let frames = decoder.feed(&buf[..len]);
            buf[..len].zeroize();
            let (_, corrupt) = decoder.take_dropped();
            if corrupt > 0 {
                debug!("{corrupt} corrupt frame headers from the radio skipped");
            }
            let mut frames = frames.into_iter();
            while let Some(frame) = frames.next() {
                let len = frame.len();
                let decoded = decode_frame(frame);
                match decoded {
                    Ok(msg) => {
                        let event = Event::Frame {
                            generation,
                            msg: Box::new(msg),
                        };
                        if let Err(mpsc::SendError(event)) = tx.send(event) {
                            // The session is gone: scrub what it will never read.
                            if let Event::Frame { mut msg, .. } = event {
                                radio::scrub(&mut msg);
                            }
                            for mut rest in frames {
                                rest.zeroize();
                            }
                            return;
                        }
                    }
                    Err(_) => warn!("a frame of {len} bytes from the radio did not decode"),
                }
            }
        };
        let _ = tx.send(Event::Down { generation, reason });
    });
}
