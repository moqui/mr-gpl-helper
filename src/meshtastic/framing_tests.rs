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

#[test]
fn encodes_header_big_endian() {
    let frame = encode(&[1, 2, 3]).unwrap();
    assert_eq!(frame, vec![0x94, 0xC3, 0x00, 0x03, 1, 2, 3]);
    let long = encode(&[7; 300]).unwrap();
    assert_eq!(&long[..4], &[0x94, 0xC3, 0x01, 0x2C]);
    assert!(encode(&[0; MAX_FRAME]).is_some());
    assert!(encode(&[0; MAX_FRAME + 1]).is_none());
}

#[test]
fn split_across_reads() {
    let frame = encode(b"hello radio").unwrap();
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    for byte in &frame {
        frames.extend(decoder.feed(&[*byte]));
    }
    assert_eq!(frames, vec![b"hello radio".to_vec()]);
    // Split inside the header and inside the payload.
    let mut decoder = Decoder::new();
    assert!(decoder.feed(&frame[..3]).is_empty());
    assert!(decoder.feed(&frame[3..7]).is_empty());
    assert_eq!(decoder.feed(&frame[7..]), vec![b"hello radio".to_vec()]);
}

#[test]
fn joined_in_one_read() {
    let mut bytes = encode(b"one").unwrap();
    bytes.extend(encode(b"").unwrap());
    bytes.extend(encode(b"three").unwrap());
    let frames = Decoder::new().feed(&bytes);
    assert_eq!(frames, vec![b"one".to_vec(), Vec::new(), b"three".to_vec()]);
}

#[test]
fn debug_text_between_frames_is_dropped() {
    let mut bytes = b"INFO | ??:??:?? 3 [Main] booting\r\n".to_vec();
    bytes.extend(encode(b"frame").unwrap());
    bytes.extend(b"more text with \xC3 and \x94 in it");
    bytes.extend(encode(b"next").unwrap());
    let mut decoder = Decoder::new();
    assert_eq!(decoder.feed(&bytes), vec![b"frame".to_vec(), b"next".to_vec()]);
    let (dropped, corrupt) = decoder.take_dropped();
    assert!(dropped > 30);
    assert_eq!(corrupt, 0);
}

#[test]
fn corrupt_length_resyncs() {
    // A header claiming 0x7FFF bytes is refused at once, and the frame after it is still read.
    let mut bytes = vec![0x94, 0xC3, 0x7F, 0xFF];
    bytes.extend(encode(b"good").unwrap());
    let mut decoder = Decoder::new();
    assert_eq!(decoder.feed(&bytes), vec![b"good".to_vec()]);
    assert_eq!(decoder.take_dropped().1, 1);
    // 513 is one over.
    let mut bytes = vec![0x94, 0xC3, 0x02, 0x01];
    bytes.extend(encode(b"ok").unwrap());
    assert_eq!(Decoder::new().feed(&bytes), vec![b"ok".to_vec()]);
}

#[test]
fn frame_starting_inside_a_bad_header() {
    // 0x94 0xC3 0x94 0xC3 0x00 0x01 0x2A: the first "header" has length 0x94C3 (corrupt); the real frame starts at its
    // third byte.
    let bytes = [0x94, 0xC3, 0x94, 0xC3, 0x00, 0x01, 0x2A];
    assert_eq!(Decoder::new().feed(&bytes), vec![vec![0x2A]]);
}

#[test]
fn doubled_start1() {
    let mut bytes = vec![0x94];
    bytes.extend(encode(b"x").unwrap());
    assert_eq!(Decoder::new().feed(&bytes), vec![b"x".to_vec()]);
}

#[test]
fn wake_bytes_are_ignored() {
    let mut bytes = vec![START2; 32];
    bytes.extend(encode(b"after wake").unwrap());
    assert_eq!(Decoder::new().feed(&bytes), vec![b"after wake".to_vec()]);
}

#[test]
fn largest_frame_is_read() {
    let payload = vec![0x55; MAX_FRAME];
    let frame = encode(&payload).unwrap();
    assert_eq!(Decoder::new().feed(&frame), vec![payload]);
}

#[test]
fn garbage_never_panics_and_stays_bounded() {
    // A cheap generator: every byte value, in many orders, with headers sprinkled in.
    let mut decoder = Decoder::new();
    let mut state: u32 = 12345;
    for _ in 0..20_000 {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let byte = (state >> 16) as u8;
        let bytes = if byte.is_multiple_of(17) {
            vec![0x94, 0xC3, byte, byte]
        } else {
            vec![byte]
        };
        for frame in decoder.feed(&bytes) {
            assert!(frame.len() <= MAX_FRAME);
        }
        assert!(decoder.buf.len() <= HEADER + MAX_FRAME);
        // The one buffer made at the start, never grown or given back.
        assert_eq!(decoder.buf.capacity(), HEADER + MAX_FRAME);
    }
}
