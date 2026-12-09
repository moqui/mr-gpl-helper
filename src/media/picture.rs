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

//! `thumbnail` and the `poster` preset: one frame of a video as a JPEG (or, for a thumbnail, a PNG), turned as the file says it is shown and
//! scaled into a box.
//!
//! - A frame at a time: the input is sought to the keyframe before it, and decoded to the first frame at or after
//!   it (the last frame when the file ends first).
//! - The best of the first milliseconds: the keyframes in the window and frames at six points across it, at most
//!   [`MAX_CANDIDATES`], scored by the variance of their brightness on a 32 x 32 grey copy; the highest wins (a black
//!   or blurred frame scores low).
//!
//! WebP is not made: the build has no WebP encoder (the server makes one from the JPEG when it wants it).

use std::ops::DerefMut;

use ff::format::context::Input;
use ff::software::scaling;
use ff::{codec, decoder, format, frame, media, Dictionary, Packet, Rational};
use ffmpeg_next as ff;
use moqui_media::proto::{Encoded, FrameAt, ImageFormat, Thumbnail, Thumbnailed, Transcode, MAX_SIDE};

use super::av::{self, Chain};
use super::files::JobFiles;
use super::job::{Job, JobError, JobResult};

/// The most frames a best-of thumbnail scores.
pub const MAX_CANDIDATES: usize = 8;
/// The window a poster picks its frame from, when no time is given.
pub const POSTER_WINDOW_MS: u64 = 10_000;
/// The longest side of a poster.
pub const POSTER_SIDE: u32 = 1920;

/// A frame made a picture (JPEG or PNG).
pub struct Picture {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub at_ms: u64,
}

pub fn thumbnail(job: &mut Job, files: &JobFiles, request: &Thumbnail) -> JobResult<Thumbnailed> {
    if request.format == ImageFormat::Webp {
        return Err(JobError::NotAvailable(
            "this helper makes JPEG and PNG pictures; its FFmpeg has no WebP encoder".to_string(),
        ));
    }
    let mut output = files.create_output(&request.output, job.id)?;
    let picture = grab(
        job,
        files,
        &request.input,
        request.at,
        request.max_width,
        request.max_height,
        request.format,
    )?;
    output.write_all(&picture.bytes)?;
    let bytes = output.commit()?;
    Ok(Thumbnailed {
        job: job.id,
        output: request.output.clone(),
        width: picture.width,
        height: picture.height,
        at_ms: picture.at_ms,
        bytes,
    })
}

/// The `poster` preset: a JPEG frame at `start_ms`, or the best of the first ten seconds, at most 1920 on its longest
/// side (or the box the parameters give).
pub fn poster(job: &mut Job, files: &JobFiles, request: &Transcode) -> JobResult<Encoded> {
    let mut output = files.create_output(&request.output, job.id)?;
    let params = &request.params;
    let at = params
        .start_ms
        .map_or(FrameAt::BestOfMs(POSTER_WINDOW_MS), FrameAt::TimeMs);
    let max_width = params.max_width.unwrap_or(POSTER_SIDE).min(POSTER_SIDE);
    let max_height = params.max_height.unwrap_or(POSTER_SIDE).min(POSTER_SIDE);
    let picture = grab(job, files, &request.input, at, max_width, max_height, ImageFormat::Jpeg)?;
    output.write_all(&picture.bytes)?;
    let bytes = output.commit()?;
    Ok(Encoded {
        job: job.id,
        output: request.output.clone(),
        bytes,
        duration_ms: None,
        width: Some(picture.width),
        height: Some(picture.height),
        container: "jpeg".to_string(),
        video_codec: Some("mjpeg".to_string()),
        audio_codec: None,
    })
}

/// The frame `at` of a file's video, turned and fitted into the box, as a JPEG or a PNG.
pub fn grab(
    job: &mut Job,
    files: &JobFiles,
    path: &str,
    at: FrameAt,
    max_width: u32,
    max_height: u32,
    image: ImageFormat,
) -> JobResult<Picture> {
    let mut input = av::open_job_input(job, files, path)?;
    let index = av::best_stream(&input, media::Type::Video)
        .ok_or_else(|| JobError::BadInput("the input has no video stream".to_string()))?;
    let rotation = av::stream_rotation(&input, index);
    let (time_base, start) = {
        let stream = input
            .stream(index)
            .ok_or_else(|| JobError::Internal("a stream disappeared".to_string()))?;
        let start = stream.start_time();
        (
            stream.time_base(),
            if start == ff::ffi::AV_NOPTS_VALUE { 0 } else { start },
        )
    };
    let total = av::duration_ms(&input);
    let mut decoder = av::video_decoder(&input, index, job.threads())?;
    job.progress(0, total);

    let at_ms = |frame: &frame::Video| frame_ms(frame, time_base, start);
    let chosen = match at {
        FrameAt::TimeMs(target) => {
            if target > 0 {
                let ts = i64::try_from(target.saturating_mul(1000)).unwrap_or(i64::MAX);
                // To the keyframe at or before it; a file that cannot seek is read from its start.
                let _ = input.seek(ts, ..ts);
            }
            let mut last: Option<frame::Video> = None;
            let mut found = None;
            decode(job, &mut input, index, &mut decoder, total, time_base, start, |frame| {
                let ms = at_ms(frame);
                if ms >= target {
                    found = Some(frame.clone());
                    return Ok(false);
                }
                last = Some(frame.clone());
                Ok(true)
            })?;
            found.or(last)
        }
        FrameAt::BestOfMs(window) => {
            let mut best: Option<(f64, frame::Video)> = None;
            let mut candidates = 0usize;
            let mut next_point = 0u64;
            let step = (window / 6).max(1);
            decode(job, &mut input, index, &mut decoder, total, time_base, start, |frame| {
                let ms = at_ms(frame);
                if best.is_some() && (ms > window || candidates >= MAX_CANDIDATES) {
                    return Ok(false);
                }
                if best.is_none() || frame.is_key() || ms >= next_point {
                    // The next point after this frame, saturating: a frame's time may be anything the file says.
                    next_point = (ms / step).saturating_add(1).saturating_mul(step);
                    candidates += 1;
                    let score = variance(frame).unwrap_or(0.0);
                    if best.as_ref().is_none_or(|(top, _)| score > *top) {
                        best = Some((score, frame.clone()));
                    }
                }
                Ok(true)
            })?;
            best.map(|(_, frame)| frame)
        }
    };
    let frame = chosen.ok_or_else(|| JobError::BadInput("no frame of the video could be decoded".to_string()))?;
    let at_ms = at_ms(&frame);
    let (bytes, width, height) = render(&decoder, time_base, &frame, rotation, max_width, max_height, image)?;
    Ok(Picture {
        bytes,
        width,
        height,
        at_ms,
    })
}

/// A frame's time from the stream's start, in milliseconds.
fn frame_ms(frame: &frame::Video, time_base: Rational, start: i64) -> u64 {
    frame
        .timestamp()
        .or(frame.pts())
        .map_or(0, |ts| av::ms(ts.saturating_sub(start), time_base))
}

/// Decodes a stream's frames into `each` until it answers `false` or the file ends; corrupt packets are passed over,
/// the job's cancel is checked between packets and frames, and its progress sent (the time from the stream's first
/// timestamp, `start`).
#[allow(clippy::too_many_arguments)]
pub fn decode<T, F>(
    job: &mut Job,
    input: &mut Input,
    index: usize,
    decoder: &mut decoder::Opened,
    total_ms: Option<u64>,
    time_base: Rational,
    start: i64,
    mut each: F,
) -> JobResult<()>
where
    T: DerefMut<Target = frame::Frame> + Empty,
    F: FnMut(&T) -> JobResult<bool>,
{
    let mut packet = Packet::empty();
    let mut frame = T::empty();
    let mut bad = 0u32;
    loop {
        job.check()?;
        match packet.read(input) {
            Ok(()) => {
                if packet.stream() != index {
                    continue;
                }
                if let Some(pts) = packet.pts() {
                    job.progress(av::ms(pts.saturating_sub(start), time_base), total_ms);
                }
                match decoder.send_packet(&packet) {
                    Ok(()) => {}
                    Err(ff::Error::InvalidData) => {
                        bad += 1;
                        if bad > 1000 {
                            return Err(JobError::BadInput("the stream is corrupt".to_string()));
                        }
                        continue;
                    }
                    Err(err) => return Err(job.ff(JobError::BadInput, "decoding", err)),
                }
                while decoder.receive_frame(&mut frame).is_ok() {
                    job.check()?;
                    if !each(&frame)? {
                        return Ok(());
                    }
                }
            }
            Err(ff::Error::Eof) => break,
            Err(ff::Error::InvalidData) => {
                bad += 1;
                if bad > 1000 {
                    return Err(JobError::BadInput("the input is corrupt".to_string()));
                }
            }
            Err(err) => return Err(job.ff(JobError::BadInput, "reading the input", err)),
        }
    }
    job.check()?;
    let _ = decoder.send_eof();
    while decoder.receive_frame(&mut frame).is_ok() {
        job.check()?;
        if !each(&frame)? {
            break;
        }
    }
    Ok(())
}

/// A frame type with an empty constructor, for [`decode`].
pub trait Empty {
    fn empty() -> Self;
}

impl Empty for frame::Video {
    fn empty() -> Self {
        frame::Video::empty()
    }
}

impl Empty for frame::Audio {
    fn empty() -> Self {
        frame::Audio::empty()
    }
}

/// The variance of a frame's brightness on a 32 x 32 grey copy.
pub fn variance(frame: &frame::Video) -> Option<f64> {
    if frame.width() == 0 || frame.height() == 0 {
        return None;
    }
    let mut scaler = scaling::Context::get(
        frame.format(),
        frame.width(),
        frame.height(),
        format::Pixel::GRAY8,
        32,
        32,
        scaling::Flags::BILINEAR,
    )
    .ok()?;
    let mut grey = frame::Video::empty();
    scaler.run(frame, &mut grey).ok()?;
    let (stride, data) = (grey.stride(0), grey.data(0));
    let mut values = Vec::with_capacity(32 * 32);
    for row in 0..32 {
        let line = data.get(row * stride..row * stride + 32)?;
        values.extend(line.iter().map(|&v| f64::from(v)));
    }
    Some(spread(&values))
}

/// The variance of some values.
pub fn spread(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    values.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / n
}

/// A frame turned and fitted into the box, as a JPEG or a PNG; its size.
fn render(
    decoder: &decoder::Video,
    time_base: Rational,
    frame: &frame::Video,
    rotation: i32,
    max_width: u32,
    max_height: u32,
    image: ImageFormat,
) -> JobResult<(Vec<u8>, u32, u32)> {
    let (encoder, pixel) = match image {
        ImageFormat::Png => ("png", format::Pixel::RGB24),
        _ => ("mjpeg", format::Pixel::YUVJ420P),
    };
    let (w, h) = if rotation == 90 || rotation == 270 {
        (frame.height(), frame.width())
    } else {
        (frame.width(), frame.height())
    };
    let (width, height) = av::fit(w, h, max_width.min(MAX_SIDE), max_height.min(MAX_SIDE));
    let spec = format!(
        "{}scale=w={width}:h={height}:flags=bicubic,format={}",
        av::rotation_filters(rotation),
        if pixel == format::Pixel::RGB24 {
            "rgb24"
        } else {
            "yuvj420p"
        },
    );
    let internal = |what: &str, err: ff::Error| JobError::Internal(format!("{what}: {err}"));
    let mut chain = Chain::video(decoder, time_base, &spec).map_err(|err| internal("the picture's filters", err))?;
    let mut frame = frame.clone();
    frame.set_pts(Some(0));
    chain
        .push(Some(&frame))
        .map_err(|err| JobError::BadInput(format!("the frame: {err}")))?;
    chain.push(None).map_err(|err| internal("the picture's filters", err))?;
    let mut out = frame::Video::empty();
    if !chain.pull(&mut out) {
        return Err(JobError::Internal("the picture's filters made no frame".to_string()));
    }
    let bytes = encode_picture(&out, encoder, pixel)?;
    Ok((bytes, out.width(), out.height()))
}

/// A frame as one picture: `mjpeg` (YUVJ420P) or `png` (RGB24).
fn encode_picture(frame: &frame::Video, name: &str, pixel: format::Pixel) -> JobResult<Vec<u8>> {
    let internal = |err: ff::Error| JobError::Internal(format!("the picture encoder: {err}"));
    let codec = ff::encoder::find_by_name(name)
        .ok_or_else(|| JobError::NotAvailable(format!("this build has no {name} encoder")))?;
    let mut encoder = codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
        .map_err(internal)?;
    encoder.set_width(frame.width());
    encoder.set_height(frame.height());
    encoder.set_format(pixel);
    encoder.set_time_base(Rational::new(1, 25));
    let mut options = Dictionary::new();
    if name == "mjpeg" {
        options.set("qmin", "2");
        options.set("qmax", "5");
        options.set("huffman", "optimal");
    }
    let mut encoder = encoder.open_with(options).map_err(internal)?;
    let mut frame = frame.clone();
    frame.set_pts(Some(0));
    encoder.send_frame(&frame).map_err(internal)?;
    encoder.send_eof().map_err(internal)?;
    let mut packet = Packet::empty();
    let mut bytes = Vec::new();
    while encoder.receive_packet(&mut packet).is_ok() {
        bytes.extend_from_slice(packet.data().unwrap_or_default());
    }
    if bytes.is_empty() {
        return Err(JobError::Internal("the picture encoder made nothing".to_string()));
    }
    Ok(bytes)
}
