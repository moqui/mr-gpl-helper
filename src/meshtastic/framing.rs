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

//! The client API's stream framing over serial and TCP (docs/meshtastic-facts.md, framing): `0x94 0xC3`, a 2-byte
//! big-endian length, then a protobuf of that length. A length over [`MAX_FRAME`] is corruption: the decoder drops the
//! `0x94` and looks again from the next byte, as the firmware does. Bytes between frames are the radio's debug text
//! on a serial port; they are counted and dropped, never logged (they may hold anything).

use zeroize::Zeroize;

/// The first framing byte.
pub const START1: u8 = 0x94;
/// The second framing byte; also the wake byte a client sends a serial radio before it starts.
pub const START2: u8 = 0xC3;
/// The longest protobuf in a frame (the firmware's `MAX_TO_FROM_RADIO_SIZE`).
pub const MAX_FRAME: usize = 512;
const HEADER: usize = 4;

/// A frame for `payload`, or `None` when it is over [`MAX_FRAME`].
pub fn encode(payload: &[u8]) -> Option<Vec<u8>> {
    if payload.len() > MAX_FRAME {
        return None;
    }
    let len = u16::try_from(payload.len()).ok()?;
    let mut frame = Vec::with_capacity(HEADER + payload.len());
    frame.extend_from_slice(&[START1, START2]);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(payload);
    Some(frame)
}

/// Frames out of bytes as they come, holding at most one header and [`MAX_FRAME`] bytes, in one buffer made once (so
/// no copy of a frame is left behind in memory a growing buffer gave back).
#[derive(Debug)]
pub struct Decoder {
    buf: Vec<u8>,
    /// Bytes dropped outside frames since the last [`Decoder::take_dropped`].
    dropped: usize,
    /// Headers refused for a length over [`MAX_FRAME`].
    corrupt: usize,
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder {
            buf: Vec::with_capacity(HEADER + MAX_FRAME),
            dropped: 0,
            corrupt: 0,
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.buf.zeroize();
    }
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder::default()
    }

    /// The whole frames' payloads that `bytes` complete.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for &byte in bytes {
            self.push(byte, &mut frames);
        }
        frames
    }

    fn push(&mut self, byte: u8, frames: &mut Vec<Vec<u8>>) {
        match self.buf.len() {
            0 => {
                if byte == START1 {
                    self.buf.push(byte);
                } else {
                    self.dropped += 1;
                }
            }
            1 => {
                if byte == START2 {
                    self.buf.push(byte);
                } else {
                    self.dropped += 1;
                    // A byte that is not START2 may itself start the real frame (0x94 0x94 0xC3 ...).
                    if byte != START1 {
                        self.buf.clear();
                    }
                }
            }
            2 => self.buf.push(byte),
            3 => {
                self.buf.push(byte);
                let len = self.len();
                if len > MAX_FRAME {
                    self.corrupt += 1;
                    self.resync();
                    // The resync may leave a whole header again, or none.
                } else if len == 0 {
                    frames.push(Vec::new());
                    self.buf.clear();
                }
            }
            _ => {
                self.buf.push(byte);
                if self.buf.len() == HEADER + self.len() {
                    frames.push(self.buf[HEADER..].to_vec());
                    // The payload may hold secrets (a channel's key in a config frame): zero it before it goes.
                    self.buf.zeroize();
                }
            }
        }
    }

    fn len(&self) -> usize {
        usize::from(u16::from_be_bytes([self.buf[2], self.buf[3]]))
    }

    /// After a bad header: drop its START1 and feed the rest again, since a frame may begin inside it.
    fn resync(&mut self) {
        let rest: Vec<u8> = self.buf[1..].to_vec();
        self.dropped += 1;
        self.buf.clear();
        let mut frames = Vec::new();
        for byte in rest {
            self.push(byte, &mut frames);
        }
        // Three bytes cannot hold a whole frame, not even an empty one (four bytes).
        debug_assert!(frames.is_empty());
    }

    /// Bytes dropped outside frames since the last call, and headers refused as corrupt.
    pub fn take_dropped(&mut self) -> (usize, usize) {
        (std::mem::take(&mut self.dropped), std::mem::take(&mut self.corrupt))
    }
}

#[cfg(test)]
#[path = "framing_tests.rs"]
mod tests;
