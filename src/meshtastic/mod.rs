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

//! `moqui-gpl-helper meshtastic`: a radio running Meshtastic, over USB serial or TCP, driven for mr-moqui through the
//! mesh helper protocol (mr-moqui's docs/interfaces/Mesh-Helper.md, plans/archive/Chat-Mesh.md §4.9). The client API's
//! facts this rests on are in docs/meshtastic-facts.md.
//!
//! - [`framing`]: the stream framing, bounded and resynchronizing.
//! - [`link`]: serial and TCP links.
//! - [`radio`]: what the radio told us, and the protobufs to and from the protocol's lines.
//! - `session`: the loop: standard input, the radio, timers, reconnects.
//! - `fake` (feature `fake`): a fake radio for the tests.

pub mod framing;
pub mod link;
pub mod radio;
mod session;

#[cfg(feature = "fake")]
pub mod fake;

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use link::Connector;

/// The session's timings. The defaults are for a radio; the tests shorten them.
#[derive(Clone, Debug)]
pub struct Options {
    /// How long a send that wants an acknowledgement waits for it before its outcome is decided.
    pub ack_timeout: Duration,
    /// How long a send waits for the radio's queue status before it is taken as accepted (older firmware).
    pub queue_wait: Duration,
    /// How long the handshake may take.
    pub handshake_timeout: Duration,
    /// How often a heartbeat goes to the radio.
    pub heartbeat: Duration,
    /// How long a radio that answers heartbeats may say nothing before the link is taken as lost (well over
    /// `heartbeat`).
    pub silence: Duration,
    /// How long a link stays up before the reconnect backoff starts again from `backoff_min`.
    pub stable: Duration,
    /// The first and the longest wait before a reconnect; it doubles between them.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            ack_timeout: Duration::from_secs(120),
            queue_wait: Duration::from_secs(3),
            handshake_timeout: Duration::from_secs(30),
            heartbeat: Duration::from_secs(60),
            silence: Duration::from_secs(200),
            stable: Duration::from_secs(60),
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
        }
    }
}

/// Why the helper ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// Standard input closed, or a `shutdown`.
    Done,
    /// mr-moqui's hello named no version this helper speaks.
    Version,
    /// Standard output closed: mr-moqui is gone.
    OutputClosed,
}

impl Exit {
    pub fn code(self) -> i32 {
        match self {
            Exit::Done => 0,
            Exit::Version => 2,
            Exit::OutputClosed => 3,
        }
    }
}

/// Runs the helper until its input closes or mr-moqui says `shutdown`: commands from `input`, lines to `output`, the
/// radio through `connector`.
pub fn run(
    connector: Arc<dyn Connector>,
    options: Options,
    input: Box<dyn Read + Send>,
    output: Box<dyn Write + Send>,
) -> Exit {
    session::Session::new(connector, options, output).run(input)
}
