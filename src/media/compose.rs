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

//! `compose`: a call recording's tracks laid out into one video (mr-moqui's plans/Media.md §2.4 and
//! docs/interfaces/Media-Helper.md, `compose`).
//!
//! - **Time.** The periods follow one another. A segment's frame is shown at its period's start, plus its
//!   `start_offset_ms`, plus the frame's own time in its file (its pts from the stream's first timestamp: WebM block
//!   times, Ogg granule positions), every sum saturating. The video has a constant frame rate; frame `n` shows, in each
//!   tile, the latest frame of that tile due by its time.
//! - **Tiles** ([`plan`], [`layout`]): a period's segments grouped by `Segment::tile` (a person's camera and
//!   microphone are one tile, a screen share its own), in the order they first appear, laid in a grid or, in a
//!   `screen_large` period with a screen share, that share large and the rest in a strip on the right. A tile's picture
//!   is fitted into it, its aspect kept, with the name's PNG (`label`) laid at its foot.
//! - **Gaps.** Where a person has no picture (before their first frame, once a camera's last frame is
//!   [`CAMERA_HOLD_MS`] old, a microphone with no camera) the tile shows the person's card (`avatar`, a PNG the server
//!   made), never made-up frames; a screen share holds its last frame to the end of its segment.
//! - **Sound.** The periods' `mix` segments (or the request's `audio`, one file from the start) placed as the pictures
//!   are, resampled for the encoder, and made continuous by `aresample`'s timestamp compensation: silence where the
//!   mix has a gap, the overlap of a cut dropped, silence to the video's end.
//! - **Inputs** are checked at the start (a refused path fails the job) and opened as the time reaches them through the
//!   helper's own handles ([`super::av::open_job_input`]); one that cannot be decoded is logged by its place, its tile
//!   shows the card (its sound is silence), and the job goes on. The cancel flag is checked before every frame.
//! - With an audio preset (`web-audio`) the sound alone is made.
//! - A long recording's periods come in a file of the job's inputs (`periods_file`), read and checked as a line's.

use std::collections::HashMap;
use std::io::Read;

use ff::format::context::{Input, Output, StreamIo};
use ff::software::scaling;
use ff::{codec, encoder, format, frame, media, ChannelLayout, Dictionary, Packet, Rational};
use ffmpeg_next as ff;
use moqui_media::proto::{
    Compose, Encoded, Layout, Preset, Segment, SegmentKind, MAX_COMPOSE_FPS, MAX_PERIODS_FILE, MAX_TILES,
};

use super::av::{self, Chain};
use super::files::JobFiles;
use super::job::{Job, JobError, JobResult};
use super::presets::{self, AudioSpec, Context, VideoSpec};
use crate::{info, warn};

/// The frame rate when the request names none.
pub const DEFAULT_FPS: u32 = 30;
/// The most pixels of a composed picture (3840 x 2160).
pub const MAX_PIXELS: u64 = 3840 * 2160;
/// The longest composed recording: a day.
pub const MAX_TOTAL_MS: u64 = 24 * 3600 * 1000;
/// How long a camera's last frame is held before its tile shows the person's card.
pub const CAMERA_HOLD_MS: u64 = 2000;
/// How far ahead of the picture the sound is made, so the muxer interleaves without holding much.
const AUDIO_LEAD_MS: u64 = 1000;
/// Corrupt packets an input may have before it is given up.
const MAX_BAD: u32 = 1000;
/// A tile's background, and the canvas's (Y; U and V are 128).
const TILE_LUMA: u8 = 24;
const CANVAS_LUMA: u8 = 16;

/// A rectangle of the picture, each value even.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// A tile of a period: its segments (indexes into the period's), its pictures and where it goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanTile {
    pub screen: bool,
    pub segments: Vec<usize>,
    pub label: Option<String>,
    pub avatar: Option<String>,
    pub rect: Rect,
}

/// A period: where it starts in the video, how long it is, its tiles and its sound's segments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanPeriod {
    pub start_ms: u64,
    pub duration_ms: u64,
    pub tiles: Vec<PlanTile>,
    pub mix: Vec<usize>,
}

impl PlanPeriod {
    pub fn end_ms(&self) -> u64 {
        self.start_ms.saturating_add(self.duration_ms)
    }
}

/// The whole video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub periods: Vec<PlanPeriod>,
    pub total_ms: u64,
}

/// An even number, at least 2.
fn even(value: u32) -> u32 {
    (value / 2 * 2).max(2)
}

/// Where each of a period's tiles goes in a `width` x `height` picture: a grid, or with `screen_large` and a screen
/// share among them, the first share large and the others in a strip on the right.
pub fn layout(layout: Layout, screens: &[bool], width: u32, height: u32) -> Vec<Rect> {
    let n = screens.len();
    if n == 0 {
        return Vec::new();
    }
    let large = screens
        .iter()
        .position(|screen| *screen)
        .filter(|_| layout == Layout::ScreenLarge);
    if let Some(large) = large {
        if n == 1 {
            return vec![Rect {
                x: 0,
                y: 0,
                w: even(width),
                h: even(height),
            }];
        }
        let strip = even(width / 5);
        let main = even(width.saturating_sub(strip));
        let others = u32::try_from(n - 1).unwrap_or(u32::MAX);
        let tile_h = even(height / others);
        let mut next = 0u32;
        return (0..n)
            .map(|index| {
                if index == large {
                    Rect {
                        x: 0,
                        y: 0,
                        w: main,
                        h: even(height),
                    }
                } else {
                    let rect = Rect {
                        x: main,
                        y: next.saturating_mul(tile_h),
                        w: strip,
                        h: tile_h,
                    };
                    next += 1;
                    rect
                }
            })
            .collect();
    }
    let count = u32::try_from(n).unwrap_or(u32::MAX);
    let cols = (1..=count)
        .find(|cols| cols.saturating_mul(*cols) >= count)
        .unwrap_or(count);
    let rows = count.div_ceil(cols);
    let (cell_w, cell_h) = (even(width / cols), even(height / rows));
    (0..count)
        .map(|index| {
            let (row, col) = (index / cols, index % cols);
            // the last row's tiles centred when it is not full
            let in_row = if row == rows - 1 { count - row * cols } else { cols };
            let offset = width.saturating_sub(in_row * cell_w) / 4 * 2;
            Rect {
                x: offset + col * cell_w,
                y: row * cell_h,
                w: cell_w,
                h: cell_h,
            }
        })
        .collect()
}

/// The size a picture of `width` x `height` takes inside `w` x `h`, its aspect kept, larger or smaller, each side even.
pub fn fit_in(width: u32, height: u32, w: u32, h: u32) -> (u32, u32) {
    let (pw, ph) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (f64::from(w) / pw).min(f64::from(h) / ph);
    let side = |value: f64, most: u32| (((value * scale).round() as u32) / 2 * 2).clamp(2, most.max(2));
    (side(pw, w), side(ph, h))
}

/// The tiles, their places and the sound of each period, from the request.
pub fn plan(request: &Compose) -> JobResult<Plan> {
    let mut start = 0u64;
    let mut periods = Vec::with_capacity(request.periods.len());
    for period in &request.periods {
        let mut keys: Vec<(String, bool)> = Vec::new();
        let mut tiles: Vec<PlanTile> = Vec::new();
        let mut mix = Vec::new();
        for (index, segment) in period.segments.iter().enumerate() {
            let Some((who, screen)) = segment.tile() else {
                mix.push(index);
                continue;
            };
            let key = (who.to_string(), screen);
            let at = match keys.iter().position(|known| *known == key) {
                Some(at) => at,
                None => {
                    keys.push(key);
                    tiles.push(PlanTile {
                        screen,
                        segments: Vec::new(),
                        label: None,
                        avatar: None,
                        rect: Rect { x: 0, y: 0, w: 2, h: 2 },
                    });
                    tiles.len() - 1
                }
            };
            let tile = &mut tiles[at];
            tile.segments.push(index);
            if tile.label.is_none() {
                tile.label.clone_from(&segment.label);
            }
            if tile.avatar.is_none() {
                tile.avatar.clone_from(&segment.avatar);
            }
        }
        if tiles.len() > MAX_TILES {
            return Err(JobError::Unsupported(format!(
                "a period has more than {MAX_TILES} tiles"
            )));
        }
        let screens: Vec<bool> = tiles.iter().map(|tile| tile.screen).collect();
        for (tile, rect) in tiles
            .iter_mut()
            .zip(layout(period.layout, &screens, request.width, request.height))
        {
            tile.rect = rect;
        }
        periods.push(PlanPeriod {
            start_ms: start,
            duration_ms: period.duration_ms,
            tiles,
            mix,
        });
        start = start.saturating_add(period.duration_ms);
    }
    if start == 0 {
        return Err(JobError::BadInput("the recording's periods have no length".to_string()));
    }
    if start > MAX_TOTAL_MS {
        return Err(JobError::Unsupported(
            "a recording over a day is not composed".to_string(),
        ));
    }
    Ok(Plan {
        periods,
        total_ms: start,
    })
}

/// The output time of frame `n` at `fps`.
pub fn frame_ms(n: u64, fps: u32) -> u64 {
    n.saturating_mul(1000) / u64::from(fps.max(1))
}

/// A request whose periods are in its `periods_file`: the file read (through the helper's own handle, at most
/// `MAX_PERIODS_FILE` bytes) and the whole request checked as a line's is.
fn with_periods(job: &Job, files: &JobFiles, request: &Compose) -> JobResult<Option<Compose>> {
    let Some(path) = &request.periods_file else {
        return Ok(None);
    };
    let file = files.open_input(path, job.cancel_flag())?;
    let mut bytes = Vec::new();
    file.take(MAX_PERIODS_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| JobError::BadInput("the periods file could not be read".to_string()))?;
    let mut full = request.clone();
    full.load_periods(&bytes)
        .map_err(|why| JobError::BadInput(format!("the periods file: {why}")))?;
    Ok(Some(full))
}

pub fn run(job: &mut Job, files: &JobFiles, request: &Compose, context: &Context) -> JobResult<Encoded> {
    let loaded = with_periods(job, files, request)?;
    let request = loaded.as_ref().unwrap_or(request);
    if request.preset == Preset::Poster {
        return Err(JobError::Unsupported(
            "a recording is not composed into a poster".to_string(),
        ));
    }
    let spec = presets::spec(&request.preset, &request.params, context)?;
    let plan = plan(request)?;
    if spec.video.is_some() && u64::from(request.width) * u64::from(request.height) > MAX_PIXELS {
        return Err(JobError::Unsupported(
            "a composed picture is over 3840 x 2160".to_string(),
        ));
    }
    // every input checked before anything is made: a path refused fails the job
    for period in &request.periods {
        for segment in &period.segments {
            files.input_path(&segment.input)?;
            for picture in [&segment.label, &segment.avatar].into_iter().flatten() {
                files.input_path(picture)?;
            }
        }
    }
    if let Some(audio) = &request.audio {
        files.input_path(audio)?;
    }
    let fps = request.frame_rate.unwrap_or(DEFAULT_FPS).clamp(1, MAX_COMPOSE_FPS);
    let mixes = mix_sources(request, &plan);
    if spec.video.is_none() && mixes.is_empty() {
        return Err(JobError::BadInput(
            "the recording has no sound to make an audio file of".to_string(),
        ));
    }
    let mut output = files.create_output(&request.output, job.id)?;
    let file = output
        .take_file()
        .ok_or_else(|| JobError::Internal("an output's file was already taken".to_string()))?;
    let io = StreamIo::from_write_seek(file)
        .map_err(|err| JobError::Internal(format!("an output could not be wrapped: {err}")))?;
    let mut octx = format::output_to_stream(io, None, Some(&spec.muxer))
        .map_err(|_| JobError::NotAvailable("this build has no muxer for the preset's container".to_string()))?;
    let global_header = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);

    let mut video = match &spec.video {
        Some(video_spec) => Some(VideoOut::new(
            video_spec,
            (request.width, request.height),
            fps,
            &mut octx,
            global_header,
            job.threads(),
        )?),
        None => None,
    };
    let mut audio = match (&spec.audio, mixes.is_empty()) {
        (Some(audio_spec), false) => Some(AudioOut::new(audio_spec, &mut octx, global_header, job.threads())?),
        _ => None,
    };
    let mut muxer_options = spec.muxer_options.clone();
    muxer_options.push(("protocol_whitelist".to_string(), "none".to_string()));
    octx.write_header_with(dictionary(&muxer_options))
        .map_err(|err| JobError::Internal(format!("the muxer's header: {err}")))?;
    if let Some(video) = video.as_mut() {
        video.stream_tb = octx.stream(video.stream).map_or(video.tb, |stream| stream.time_base());
    }
    if let Some(audio) = audio.as_mut() {
        audio.stream_tb = octx.stream(audio.stream).map_or(audio.tb, |stream| stream.time_base());
    }
    let mut sound = Sound::new(mixes);

    if let Some(video) = video.as_mut() {
        let mut pictures = Pictures::default();
        let mut tiles: Vec<TileState> = Vec::new();
        let mut period_index = usize::MAX;
        let frames = plan.total_ms.saturating_mul(u64::from(fps)).div_ceil(1000);
        for n in 0..frames {
            job.check()?;
            let at = frame_ms(n, fps);
            let current = plan
                .periods
                .iter()
                .position(|period| at < period.end_ms())
                .unwrap_or(plan.periods.len() - 1);
            if current != period_index {
                period_index = current;
                tiles = plan.periods[current]
                    .tiles
                    .iter()
                    .map(|_| TileState::default())
                    .collect();
            }
            let mut frame = Frame {
                job: &*job,
                files,
                period: &plan.periods[current],
                segments: &request.periods[current].segments,
                pictures: &mut pictures,
                at,
            };
            let canvas = frame.compose(&mut tiles, request.width, request.height)?;
            if let Some(audio) = audio.as_mut() {
                sound.pump(job, files, audio, &mut octx, at.saturating_add(AUDIO_LEAD_MS))?;
            }
            video.send(canvas, n, &mut octx)?;
            job.progress(at, Some(plan.total_ms));
            if n == 0 {
                job.hold();
            }
        }
        video.finish(&mut octx)?;
    }
    if let Some(audio) = audio.as_mut() {
        if video.is_none() {
            // the sound alone: made a second at a time, with progress
            let mut until = 0u64;
            while until < plan.total_ms {
                job.check()?;
                until = until.saturating_add(1000).min(plan.total_ms);
                sound.pump(job, files, audio, &mut octx, until)?;
                job.progress(until, Some(plan.total_ms));
                job.hold();
            }
        }
        sound.pump(job, files, audio, &mut octx, plan.total_ms)?;
        audio.finish(plan.total_ms, &mut octx)?;
    }
    job.check()?;
    octx.write_trailer()
        .map_err(|err| JobError::Internal(format!("the muxer's trailer: {err}")))?;
    drop(octx);
    let bytes = output.commit()?;
    info!(
        "job {}: composed {} periods, {} ms, {} sound segments unreadable",
        job.id,
        plan.periods.len(),
        plan.total_ms,
        sound.unreadable
    );
    let duration_ms = [
        video.as_ref().and_then(|v| v.end_ms),
        audio.as_ref().and_then(|a| a.end_ms),
    ]
    .into_iter()
    .flatten()
    .max();
    Ok(Encoded {
        job: job.id,
        output: request.output.clone(),
        bytes,
        duration_ms,
        width: video.as_ref().map(|_| request.width),
        height: video.as_ref().map(|_| request.height),
        container: spec.container.clone(),
        video_codec: video.as_ref().map(|v| v.codec.clone()),
        audio_codec: audio.as_ref().map(|a| a.codec.clone()),
    })
}

fn dictionary(options: &[(String, String)]) -> Dictionary<'static> {
    let mut dictionary = Dictionary::new();
    for (key, value) in options {
        dictionary.set(key, value);
    }
    dictionary
}

/// Rescales a timestamp between time bases, saturating.
fn rescale(ts: i64, from: Rational, to: Rational) -> i64 {
    let den = i128::from(from.denominator()) * i128::from(to.numerator());
    if den == 0 {
        return ts;
    }
    let num = i128::from(ts) * i128::from(from.numerator()) * i128::from(to.denominator());
    i64::try_from(num / den).unwrap_or(if num < 0 { i64::MIN } else { i64::MAX })
}

// ---- Pictures ----

/// What a tile has shown last: the frame, when it was due, the segment it came from.
struct Shown {
    at_ms: u64,
    segment: usize,
    frame: frame::Video,
    generation: u64,
}

/// A scaler for one source format and size to one tile size.
type ScalerKey = (format::Pixel, u32, u32, u32, u32);

#[derive(Default)]
struct TileState {
    /// A reader per segment of the tile, opened when its time comes; `None` once closed or unreadable.
    readers: HashMap<usize, Option<VideoReader>>,
    shown: Option<Shown>,
    generation: u64,
    /// The shown frame scaled for the tile: its generation, the picture, where it goes.
    scaled: Option<(u64, frame::Video, Rect)>,
    scaler: Option<(ScalerKey, scaling::Context)>,
}

/// A video segment read as the time reaches it.
struct VideoReader {
    input: Input,
    index: usize,
    decoder: ff::decoder::Video,
    time_base: Rational,
    start: i64,
    /// The output time of its first timestamp, and the end of its period.
    base_ms: u64,
    end_ms: u64,
    pending: Option<(u64, frame::Video)>,
    input_done: bool,
    flushed: bool,
    finished: bool,
    bad: u32,
}

impl VideoReader {
    fn open(job: &Job, files: &JobFiles, path: &str, base_ms: u64, end_ms: u64) -> JobResult<VideoReader> {
        let input = av::open_job_input(job, files, path)?;
        let index = av::best_stream(&input, media::Type::Video)
            .ok_or_else(|| JobError::BadInput("a video segment has no video stream".to_string()))?;
        let decoder = av::video_decoder(&input, index, job.threads())?;
        let stream = input
            .stream(index)
            .ok_or_else(|| JobError::Internal("a stream disappeared".to_string()))?;
        let (time_base, start) = (stream.time_base(), av::start_of(&stream));
        Ok(VideoReader {
            input,
            index,
            decoder,
            time_base,
            start,
            base_ms,
            end_ms,
            pending: None,
            input_done: false,
            flushed: false,
            finished: false,
            bad: 0,
        })
    }

    /// The next frame and its output time; none at the end (or past its period).
    fn next(&mut self, job: &Job) -> JobResult<Option<(u64, frame::Video)>> {
        let mut decoded = frame::Video::empty();
        let mut packet = Packet::empty();
        loop {
            job.check()?;
            if self.finished {
                return Ok(None);
            }
            if self.decoder.receive_frame(&mut decoded).is_ok() {
                let ts = decoded.timestamp().unwrap_or(self.start);
                let at = self
                    .base_ms
                    .saturating_add(av::ms(ts.saturating_sub(self.start), self.time_base));
                if at >= self.end_ms {
                    self.finished = true;
                    return Ok(None);
                }
                return Ok(Some((at, decoded)));
            }
            if self.flushed {
                self.finished = true;
                return Ok(None);
            }
            if self.input_done {
                let _ = self.decoder.send_eof();
                self.flushed = true;
                continue;
            }
            match packet.read(&mut self.input) {
                Ok(()) => {
                    if packet.stream() != self.index {
                        continue;
                    }
                    match self.decoder.send_packet(&packet) {
                        Ok(()) => {}
                        Err(ff::Error::InvalidData) => self.bad += 1,
                        Err(err) => return Err(job.ff(JobError::BadInput, "decoding a segment", err)),
                    }
                }
                Err(ff::Error::Eof) => self.input_done = true,
                Err(ff::Error::InvalidData) => self.bad += 1,
                Err(err) => return Err(job.ff(JobError::BadInput, "reading a segment", err)),
            }
            if self.bad > MAX_BAD {
                return Err(JobError::BadInput("a segment is corrupt".to_string()));
            }
        }
    }

    /// The latest frame due by `at`, if a new one is.
    fn take_until(&mut self, job: &Job, at: u64) -> JobResult<Option<(u64, frame::Video)>> {
        if self.pending.is_none() {
            self.pending = self.next(job)?;
        }
        let mut latest = None;
        while self.pending.as_ref().is_some_and(|(due, _)| *due <= at) {
            latest = self.pending.take();
            self.pending = self.next(job)?;
        }
        Ok(latest)
    }

    fn exhausted(&self) -> bool {
        self.finished && self.pending.is_none()
    }
}

/// The PNGs, decoded once and kept scaled at the sizes asked for.
#[derive(Default)]
struct Pictures {
    decoded: HashMap<String, Option<frame::Video>>,
    scaled: HashMap<(String, u32, u32), frame::Video>,
}

impl Pictures {
    /// The size of the picture at `path`; none when it cannot be read (logged once).
    fn size(&mut self, job: &Job, files: &JobFiles, path: &str) -> Option<(u32, u32)> {
        if !self.decoded.contains_key(path) {
            let decoded = decode_picture(job, files, path)
                .map_err(|err| warn!("job {}: a picture of the composition was not read: {err}", job.id))
                .ok();
            self.decoded.insert(path.to_string(), decoded);
        }
        self.decoded
            .get(path)?
            .as_ref()
            .map(|frame| (frame.width(), frame.height()))
    }

    /// The picture at `path` as YUVA 4:2:0 at `w` x `h`.
    fn get(&mut self, job: &Job, files: &JobFiles, path: &str, w: u32, h: u32) -> Option<&frame::Video> {
        self.size(job, files, path)?;
        let key = (path.to_string(), w, h);
        if !self.scaled.contains_key(&key) {
            let source = self.decoded.get(path)?.as_ref()?;
            let mut scaler = scaling::Context::get(
                source.format(),
                source.width(),
                source.height(),
                format::Pixel::YUVA420P,
                w,
                h,
                scaling::Flags::BICUBIC,
            )
            .ok()?;
            let mut out = frame::Video::new(format::Pixel::YUVA420P, w, h);
            scaler.run(source, &mut out).ok()?;
            self.scaled.insert(key.clone(), out);
        }
        self.scaled.get(&key)
    }
}

/// The first frame of a picture file (a PNG).
fn decode_picture(job: &Job, files: &JobFiles, path: &str) -> JobResult<frame::Video> {
    let mut input = av::open_job_input(job, files, path)?;
    let index = av::best_stream(&input, media::Type::Video)
        .ok_or_else(|| JobError::BadInput("a picture has no image".to_string()))?;
    let mut decoder = av::video_decoder(&input, index, 1)?;
    let mut packet = Packet::empty();
    let mut decoded = frame::Video::empty();
    while packet.read(&mut input).is_ok() {
        job.check()?;
        if packet.stream() == index {
            let _ = decoder.send_packet(&packet);
            if decoder.receive_frame(&mut decoded).is_ok() {
                return Ok(decoded);
            }
        }
    }
    let _ = decoder.send_eof();
    if decoder.receive_frame(&mut decoded).is_ok() {
        return Ok(decoded);
    }
    Err(JobError::BadInput("a picture decoded to nothing".to_string()))
}

/// A rectangle of the canvas filled with a grey of `luma`.
fn fill(canvas: &mut frame::Video, rect: Rect, luma: u8) {
    let (cw, ch) = (canvas.width(), canvas.height());
    for plane in 0..3 {
        let shift = u32::from(plane > 0);
        let value = if plane == 0 { luma } else { 128 };
        let (x, y, w, h) = (rect.x >> shift, rect.y >> shift, rect.w >> shift, rect.h >> shift);
        let (pw, ph) = (cw >> shift, ch >> shift);
        let stride = canvas.stride(plane);
        let data = canvas.data_mut(plane);
        for row in y..(y + h).min(ph) {
            let start = row as usize * stride + x as usize;
            let end = row as usize * stride + (x + w).min(pw) as usize;
            if let Some(line) = data.get_mut(start..end) {
                line.fill(value);
            }
        }
    }
}

/// A YUV 4:2:0 picture copied onto the canvas at `x`, `y` (even), clipped to it.
fn blit(canvas: &mut frame::Video, picture: &frame::Video, x: u32, y: u32) {
    let (cw, ch) = (canvas.width(), canvas.height());
    for plane in 0..3 {
        let shift = u32::from(plane > 0);
        let (px, py) = (x >> shift, y >> shift);
        let w = (picture.width() >> shift).min((cw >> shift).saturating_sub(px)) as usize;
        let h = (picture.height() >> shift).min((ch >> shift).saturating_sub(py));
        let (ds, ss) = (canvas.stride(plane), picture.stride(plane));
        let source = picture.data(plane);
        let target = canvas.data_mut(plane);
        for row in 0..h {
            let d = (py + row) as usize * ds + px as usize;
            let s = row as usize * ss;
            if let (Some(to), Some(from)) = (target.get_mut(d..d + w), source.get(s..s + w)) {
                to.copy_from_slice(from);
            }
        }
    }
}

/// A YUVA 4:2:0 picture laid over the canvas at `x`, `y` (even) by its alpha, clipped to it.
fn blend(canvas: &mut frame::Video, picture: &frame::Video, x: u32, y: u32) {
    let (cw, ch) = (canvas.width(), canvas.height());
    let alpha_stride = picture.stride(3);
    let alpha = picture.data(3);
    for plane in 0..3 {
        let shift = u32::from(plane > 0);
        let (px, py) = (x >> shift, y >> shift);
        let w = (picture.width() >> shift).min((cw >> shift).saturating_sub(px));
        let h = (picture.height() >> shift).min((ch >> shift).saturating_sub(py));
        let (ds, ss) = (canvas.stride(plane), picture.stride(plane));
        let source = picture.data(plane);
        let target = canvas.data_mut(plane);
        for row in 0..h {
            for col in 0..w {
                let a_at = ((row << shift) as usize) * alpha_stride + (col << shift) as usize;
                let a = u32::from(alpha.get(a_at).copied().unwrap_or(0));
                if a == 0 {
                    continue;
                }
                let s = row as usize * ss + col as usize;
                let d = (py + row) as usize * ds + (px + col) as usize;
                if let (Some(from), Some(to)) = (source.get(s), target.get_mut(d)) {
                    *to = ((u32::from(*from) * a + u32::from(*to) * (255 - a) + 127) / 255) as u8;
                }
            }
        }
    }
}

/// The making of one frame of a period.
struct Frame<'a> {
    job: &'a Job,
    files: &'a JobFiles,
    period: &'a PlanPeriod,
    segments: &'a [Segment],
    pictures: &'a mut Pictures,
    at: u64,
}

impl Frame<'_> {
    /// The frame: each tile's latest picture, or the person's card where there is none.
    fn compose(&mut self, tiles: &mut [TileState], width: u32, height: u32) -> JobResult<frame::Video> {
        let mut canvas = frame::Video::new(format::Pixel::YUV420P, width, height);
        let whole = Rect {
            x: 0,
            y: 0,
            w: width,
            h: height,
        };
        fill(&mut canvas, whole, CANVAS_LUMA);
        let period = self.period;
        for (tile, state) in period.tiles.iter().zip(tiles.iter_mut()) {
            fill(&mut canvas, tile.rect, TILE_LUMA);
            for &index in &tile.segments {
                self.advance(state, index)?;
            }
            if self.visible(state) {
                self.scale(state, tile.rect)?;
                if let Some((_, picture, inner)) = state.scaled.as_ref() {
                    blit(&mut canvas, picture, inner.x, inner.y);
                    if let Some(label) = &tile.label {
                        self.lay_label(&mut canvas, label, *inner);
                    }
                }
            } else if let Some(avatar) = &tile.avatar {
                self.lay_card(&mut canvas, avatar, tile.rect);
            }
        }
        Ok(canvas)
    }

    /// A tile's video segment read up to the frame's time: its reader opened when its time comes, closed after it.
    fn advance(&mut self, state: &mut TileState, index: usize) -> JobResult<()> {
        let (job, at, period) = (self.job, self.at, self.period);
        let segment = &self.segments[index];
        if !matches!(segment.kind, SegmentKind::Camera | SegmentKind::Screen) {
            return Ok(());
        }
        let seg_start = period.start_ms.saturating_add(segment.start_offset_ms);
        let seg_end = seg_start.saturating_add(segment.duration_ms).min(period.end_ms());
        if at < seg_start {
            return Ok(());
        }
        let reader = match state.readers.entry(index) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if at > seg_end.saturating_add(CAMERA_HOLD_MS) {
                    return Ok(());
                }
                let opened = match VideoReader::open(job, self.files, &segment.input, seg_start, period.end_ms()) {
                    Ok(reader) => Some(reader),
                    Err(err @ (JobError::Cancelled | JobError::Refused(_))) => return Err(err),
                    Err(err) => {
                        warn!("job {}: segment {index} of a period was not read: {err}", job.id);
                        None
                    }
                };
                entry.insert(opened)
            }
        };
        let Some(reader) = reader.as_mut() else {
            return Ok(());
        };
        let close = match reader.take_until(job, at) {
            Ok(due) => {
                if let Some((due, frame)) = due {
                    if state.shown.as_ref().is_none_or(|shown| due >= shown.at_ms) {
                        state.generation += 1;
                        state.shown = Some(Shown {
                            at_ms: due,
                            segment: index,
                            frame,
                            generation: state.generation,
                        });
                    }
                }
                reader.exhausted() || at > seg_end.saturating_add(CAMERA_HOLD_MS)
            }
            Err(JobError::Cancelled) => return Err(JobError::Cancelled),
            Err(err) => {
                warn!("job {}: segment {index} of a period stopped: {err}", job.id);
                true
            }
        };
        if close {
            // its last frame stays as the tile's
            state.readers.insert(index, None);
        }
        Ok(())
    }

    /// Whether the tile's last frame still shows: a camera's for [`CAMERA_HOLD_MS`], a screen share's to its end.
    fn visible(&self, state: &TileState) -> bool {
        state.shown.as_ref().is_some_and(|shown| {
            let segment = &self.segments[shown.segment];
            let held = self.at.saturating_sub(shown.at_ms) <= CAMERA_HOLD_MS;
            match segment.kind {
                SegmentKind::Screen => {
                    let seg_end = self
                        .period
                        .start_ms
                        .saturating_add(segment.start_offset_ms)
                        .saturating_add(segment.duration_ms);
                    held || self.at <= seg_end
                }
                _ => held,
            }
        })
    }

    /// The tile's last frame fitted into it, made again only when the frame changed.
    fn scale(&mut self, state: &mut TileState, rect: Rect) -> JobResult<()> {
        let Some(shown) = state.shown.as_ref() else {
            return Ok(());
        };
        if state
            .scaled
            .as_ref()
            .is_some_and(|(generation, _, _)| *generation == shown.generation)
        {
            return Ok(());
        }
        let source = &shown.frame;
        let (w, h) = fit_in(source.width(), source.height(), rect.w, rect.h);
        let key = (source.format(), source.width(), source.height(), w, h);
        if state.scaler.as_ref().is_none_or(|(known, _)| *known != key) {
            let made = scaling::Context::get(
                source.format(),
                source.width(),
                source.height(),
                format::Pixel::YUV420P,
                w,
                h,
                scaling::Flags::BILINEAR,
            )
            .map_err(|err| JobError::Internal(format!("a tile's scaler: {err}")))?;
            state.scaler = Some((key, made));
        }
        let mut out = frame::Video::new(format::Pixel::YUV420P, w, h);
        if let Some((_, scaler)) = state.scaler.as_mut() {
            scaler
                .run(source, &mut out)
                .map_err(|err| JobError::BadInput(format!("a frame of a segment: {err}")))?;
        }
        let inner = Rect {
            x: rect.x + (rect.w - w) / 4 * 2,
            y: rect.y + (rect.h - h) / 4 * 2,
            w,
            h,
        };
        state.scaled = Some((shown.generation, out, inner));
        Ok(())
    }

    /// The person's card fitted into the tile, centred.
    fn lay_card(&mut self, canvas: &mut frame::Video, avatar: &str, rect: Rect) {
        let Some((pw, ph)) = self.pictures.size(self.job, self.files, avatar) else {
            return;
        };
        let (w, h) = fit_in(pw, ph, rect.w, rect.h);
        let (x, y) = (rect.x + (rect.w - w) / 4 * 2, rect.y + (rect.h - h) / 4 * 2);
        if let Some(picture) = self.pictures.get(self.job, self.files, avatar, w, h) {
            blend(canvas, picture, x, y);
        }
    }

    /// The name's PNG at the foot of a tile's picture: within its width and a sixth of its height (at least 16), never
    /// larger than it was made.
    fn lay_label(&mut self, canvas: &mut frame::Video, label: &str, inner: Rect) {
        let Some((pw, ph)) = self.pictures.size(self.job, self.files, label) else {
            return;
        };
        let margin = even((inner.h / 40).max(2));
        let box_w = inner.w.saturating_sub(margin * 2).max(2);
        let box_h = (inner.h / 6).max(16).min(inner.h);
        let (w, h) = av::fit(pw, ph, box_w, box_h);
        let x = inner.x + margin;
        let y = (inner.y + inner.h).saturating_sub(h + margin) / 2 * 2;
        if let Some(picture) = self.pictures.get(self.job, self.files, label, w, h) {
            blend(canvas, picture, x, y);
        }
    }
}

// ---- The encoders ----

struct VideoOut {
    encoder: encoder::Video,
    stream: usize,
    tb: Rational,
    stream_tb: Rational,
    codec: String,
    pixel: format::Pixel,
    convert: Option<scaling::Context>,
    end_ms: Option<u64>,
}

impl VideoOut {
    fn new(
        spec: &VideoSpec,
        (width, height): (u32, u32),
        fps: u32,
        octx: &mut Output,
        global_header: bool,
        threads: usize,
    ) -> JobResult<VideoOut> {
        let codec = ff::encoder::find_by_name(&spec.encoder)
            .ok_or_else(|| JobError::NotAvailable(format!("this build has no {} encoder", spec.encoder)))?;
        let pixel = match &spec.pixel {
            Some(name) => name
                .parse::<format::Pixel>()
                .map_err(|_| JobError::Internal("a preset names an unknown pixel format".to_string()))?,
            None => codec
                .video()
                .ok()
                .and_then(|video| video.formats().and_then(|mut formats| formats.next()))
                .unwrap_or(format::Pixel::YUV420P),
        };
        let fps = i32::try_from(fps).unwrap_or(30);
        let tb = Rational::new(1, fps);
        let mut context = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .map_err(|err| JobError::Internal(format!("the video encoder: {err}")))?;
        context.set_width(width);
        context.set_height(height);
        context.set_format(pixel);
        context.set_time_base(tb);
        context.set_frame_rate(Some(Rational::new(fps, 1)));
        context.set_bit_rate(spec.bit_rate.unwrap_or(0));
        if global_header {
            context.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let mut options = vec![("threads".to_string(), threads.max(1).to_string())];
        options.extend(spec.options.iter().cloned());
        let encoder = context
            .open_with(dictionary(&options))
            .map_err(|err| JobError::NotAvailable(format!("the video encoder would not open: {err}")))?;
        let mut stream = octx
            .add_stream(codec)
            .map_err(|err| JobError::Internal(format!("the muxer's video stream: {err}")))?;
        stream.set_parameters(&encoder);
        stream.set_time_base(tb);
        let convert = if pixel == format::Pixel::YUV420P {
            None
        } else {
            Some(
                scaling::Context::get(
                    format::Pixel::YUV420P,
                    width,
                    height,
                    pixel,
                    width,
                    height,
                    scaling::Flags::BILINEAR,
                )
                .map_err(|err| JobError::Internal(format!("the picture's conversion: {err}")))?,
            )
        };
        Ok(VideoOut {
            encoder,
            stream: stream.index(),
            tb,
            stream_tb: tb,
            codec: codec.id().name().to_string(),
            pixel,
            convert,
            end_ms: None,
        })
    }

    fn send(&mut self, canvas: frame::Video, n: u64, octx: &mut Output) -> JobResult<()> {
        let mut picture = match self.convert.as_mut() {
            Some(convert) => {
                let mut converted = frame::Video::new(self.pixel, canvas.width(), canvas.height());
                convert
                    .run(&canvas, &mut converted)
                    .map_err(|err| JobError::Internal(format!("the picture's conversion: {err}")))?;
                converted
            }
            None => canvas,
        };
        picture.set_pts(Some(i64::try_from(n).unwrap_or(i64::MAX)));
        self.encoder
            .send_frame(&picture)
            .map_err(|err| JobError::Internal(format!("the video encoder: {err}")))?;
        self.drain(octx)
    }

    fn drain(&mut self, octx: &mut Output) -> JobResult<()> {
        let mut packet = Packet::empty();
        while self.encoder.receive_packet(&mut packet).is_ok() {
            if let Some(pts) = packet.pts() {
                let end = av::ms(pts.saturating_add(packet.duration().max(1)), self.tb);
                self.end_ms = Some(self.end_ms.map_or(end, |known| known.max(end)));
            }
            packet.set_stream(self.stream);
            packet.rescale_ts(self.tb, self.stream_tb);
            packet
                .write_interleaved(octx)
                .map_err(|err| JobError::Internal(format!("the muxer: {err}")))?;
        }
        Ok(())
    }

    fn finish(&mut self, octx: &mut Output) -> JobResult<()> {
        self.encoder
            .send_eof()
            .map_err(|err| JobError::Internal(format!("the video encoder: {err}")))?;
        self.drain(octx)
    }
}

/// The sound's encoder, behind a chain that makes the placed frames continuous (`aresample` with timestamp
/// compensation: silence in a gap, an overlap dropped) and cuts them to the encoder's frame size.
struct AudioOut {
    encoder: encoder::Audio,
    chain: Chain,
    chain_tb: Rational,
    stream: usize,
    tb: Rational,
    stream_tb: Rational,
    codec: String,
    rate: u32,
    layout: ChannelLayout,
    layout_name: &'static str,
    /// The end of what was pushed, in samples.
    pushed: i64,
    end_ms: Option<u64>,
}

impl AudioOut {
    fn new(spec: &AudioSpec, octx: &mut Output, global_header: bool, threads: usize) -> JobResult<AudioOut> {
        let codec = ff::encoder::find_by_name(&spec.encoder)
            .ok_or_else(|| JobError::NotAvailable(format!("this build has no {} encoder", spec.encoder)))?;
        let audio_codec = codec
            .audio()
            .map_err(|_| JobError::Internal("a preset's audio encoder is not one".to_string()))?;
        let rates: Vec<u32> = audio_codec
            .rates()
            .map(|rates| rates.filter_map(|rate| u32::try_from(rate).ok()).collect())
            .unwrap_or_default();
        let wanted = spec.rate.unwrap_or(48_000);
        let rate = if rates.is_empty() || rates.contains(&wanted) {
            wanted
        } else {
            rates
                .iter()
                .copied()
                .min_by_key(|rate| rate.abs_diff(wanted))
                .unwrap_or(48_000)
        };
        let (layout, layout_name) = if spec.mono {
            (ChannelLayout::MONO, "mono")
        } else {
            (ChannelLayout::STEREO, "stereo")
        };
        let sample = audio_codec
            .formats()
            .and_then(|mut formats| formats.next())
            .filter(|sample| av::sample_name(*sample).is_some())
            .unwrap_or(format::Sample::F32(format::sample::Type::Planar));
        let sample_name = av::sample_name(sample).unwrap_or("fltp");
        let rate_i = i32::try_from(rate).unwrap_or(48_000);
        let tb = Rational::new(1, rate_i);
        let mut context = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .map_err(|err| JobError::Internal(format!("the audio encoder: {err}")))?;
        context.set_rate(rate_i);
        context.set_channel_layout(layout);
        context.set_format(sample);
        context.set_time_base(tb);
        if let Some(bit_rate) = spec.bit_rate {
            context.set_bit_rate(bit_rate);
        }
        if global_header {
            context.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let mut options = vec![("threads".to_string(), threads.max(1).to_string())];
        options.extend(spec.options.iter().cloned());
        let encoder = context
            .open_with(dictionary(&options))
            .map_err(|err| JobError::NotAvailable(format!("the audio encoder would not open: {err}")))?;
        let mut chain_spec = "aresample=async=1:min_hard_comp=0.020:first_pts=0,".to_string();
        if spec.loudnorm {
            chain_spec.push_str(presets::LOUDNORM);
            chain_spec.push(',');
        }
        if let Some(filter) = &spec.filter {
            chain_spec.push_str(filter);
            chain_spec.push(',');
        }
        chain_spec.push_str(&format!(
            "aresample={rate},aformat=sample_fmts={sample_name}:channel_layouts={layout_name}:sample_rates={rate}"
        ));
        let mut chain = Chain::audio_of(tb, rate, "fltp", layout, &chain_spec)
            .map_err(|err| JobError::Internal(format!("the sound's filters: {err}")))?;
        if !codec
            .capabilities()
            .contains(codec::capabilities::Capabilities::VARIABLE_FRAME_SIZE)
            && encoder.frame_size() > 0
        {
            chain.set_frame_size(encoder.frame_size());
        }
        let chain_tb = chain.time_base();
        let mut stream = octx
            .add_stream(codec)
            .map_err(|err| JobError::Internal(format!("the muxer's audio stream: {err}")))?;
        stream.set_parameters(&encoder);
        stream.set_time_base(tb);
        Ok(AudioOut {
            encoder,
            chain,
            chain_tb,
            stream: stream.index(),
            tb,
            stream_tb: tb,
            codec: codec.id().name().to_string(),
            rate,
            layout,
            layout_name,
            pushed: 0,
            end_ms: None,
        })
    }

    fn samples_of(&self, ms: u64) -> i64 {
        rescale(i64::try_from(ms).unwrap_or(i64::MAX), Rational::new(1, 1000), self.tb)
    }

    /// A placed frame (pts in samples of the video's time) in.
    fn push(&mut self, frame: &frame::Audio, octx: &mut Output) -> JobResult<()> {
        let end = frame
            .pts()
            .unwrap_or(self.pushed)
            .saturating_add(i64::try_from(frame.samples()).unwrap_or(0));
        match self.chain.push(Some(frame)) {
            Ok(()) | Err(ff::Error::Eof) => {}
            Err(err) => return Err(JobError::Internal(format!("the sound's filters: {err}"))),
        }
        self.pushed = self.pushed.max(end);
        self.encode(octx)
    }

    fn encode(&mut self, octx: &mut Output) -> JobResult<()> {
        let mut filtered = frame::Audio::empty();
        while self.chain.pull(&mut filtered) {
            let pts = filtered.pts().map(|pts| rescale(pts, self.chain_tb, self.tb));
            filtered.set_pts(pts);
            self.encoder
                .send_frame(&filtered)
                .map_err(|err| JobError::Internal(format!("the audio encoder: {err}")))?;
            self.drain(octx)?;
        }
        Ok(())
    }

    fn drain(&mut self, octx: &mut Output) -> JobResult<()> {
        let mut packet = Packet::empty();
        while self.encoder.receive_packet(&mut packet).is_ok() {
            if let Some(pts) = packet.pts() {
                let end = av::ms(pts.saturating_add(packet.duration()), self.tb);
                self.end_ms = Some(self.end_ms.map_or(end, |known| known.max(end)));
            }
            packet.set_stream(self.stream);
            packet.rescale_ts(self.tb, self.stream_tb);
            packet
                .write_interleaved(octx)
                .map_err(|err| JobError::Internal(format!("the muxer: {err}")))?;
        }
        Ok(())
    }

    /// Silence to the video's end, then the chain and the encoder flushed.
    fn finish(&mut self, total_ms: u64, octx: &mut Output) -> JobResult<()> {
        let total = self.samples_of(total_ms);
        if self.pushed < total {
            // one frame at the end: the compensation fills the gap before it with silence
            let samples = usize::try_from((total - self.pushed).min(1024)).unwrap_or(1024);
            let mut silence =
                frame::Audio::new(format::Sample::F32(format::sample::Type::Planar), samples, self.layout);
            silence.set_rate(self.rate);
            for plane in 0..silence.planes() {
                silence.data_mut(plane).fill(0);
            }
            silence.set_pts(Some(total - i64::try_from(samples).unwrap_or(0)));
            self.push(&silence, octx)?;
        }
        match self.chain.push(None) {
            Ok(()) | Err(ff::Error::Eof) => {}
            Err(err) => return Err(JobError::Internal(format!("the sound's filters: {err}"))),
        }
        self.encode(octx)?;
        self.encoder
            .send_eof()
            .map_err(|err| JobError::Internal(format!("the audio encoder: {err}")))?;
        self.drain(octx)
    }
}

// ---- The sound ----

/// A file of the sound: where its first timestamp goes in the video, and the end of its period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixSource {
    pub input: String,
    pub base_ms: u64,
    pub end_ms: u64,
    /// Its place, for the log: the period and the segment.
    pub place: (usize, usize),
}

/// The sound's files in the order they start: the periods' `mix` segments, else the request's `audio` from the start.
pub fn mix_sources(request: &Compose, plan: &Plan) -> Vec<MixSource> {
    let mut sources: Vec<MixSource> = plan
        .periods
        .iter()
        .enumerate()
        .flat_map(|(p, period)| {
            period.mix.iter().map(move |&index| {
                let segment = &request.periods[p].segments[index];
                MixSource {
                    input: segment.input.clone(),
                    base_ms: period.start_ms.saturating_add(segment.start_offset_ms),
                    end_ms: period.end_ms(),
                    place: (p, index),
                }
            })
        })
        .collect();
    if sources.is_empty() {
        if let Some(audio) = &request.audio {
            sources.push(MixSource {
                input: audio.clone(),
                base_ms: 0,
                end_ms: plan.total_ms,
                place: (0, usize::MAX),
            });
        }
    }
    sources.sort_by_key(|source| source.base_ms);
    sources
}

/// A file of the sound being read: decoded, resampled to the encoder's rate and layout, and placed.
struct MixReader {
    input: Input,
    index: usize,
    decoder: ff::decoder::Audio,
    convert: Chain,
    convert_tb: Rational,
    /// The file's first timestamp, its place in the video and its period's end, in samples.
    start: i64,
    base: i64,
    end: i64,
    layout: ChannelLayout,
    input_done: bool,
    decoder_flushed: bool,
    chain_flushed: bool,
    bad: u32,
}

impl MixReader {
    fn open(job: &Job, files: &JobFiles, source: &MixSource, out: &AudioOut) -> JobResult<MixReader> {
        let input = av::open_job_input(job, files, &source.input)?;
        let index = av::best_stream(&input, media::Type::Audio)
            .ok_or_else(|| JobError::BadInput("a sound segment has no audio stream".to_string()))?;
        let decoder = av::audio_decoder(&input, index, job.threads())?;
        let stream = input
            .stream(index)
            .ok_or_else(|| JobError::Internal("a stream disappeared".to_string()))?;
        let time_base = stream.time_base();
        let start_ts = av::start_of(&stream);
        let mut convert = Chain::audio(
            &decoder,
            time_base,
            &format!(
                "aresample={},aformat=sample_fmts=fltp:channel_layouts={}",
                out.rate, out.layout_name
            ),
        )
        .map_err(|err| JobError::BadInput(format!("a sound segment's filters: {err}")))?;
        let convert_tb = convert.time_base();
        let layout = av::layout_of(decoder.channel_layout(), decoder.channels());
        Ok(MixReader {
            start: rescale(start_ts, time_base, out.tb),
            base: out.samples_of(source.base_ms),
            end: out.samples_of(source.end_ms),
            input,
            index,
            decoder,
            convert,
            convert_tb,
            layout,
            input_done: false,
            decoder_flushed: false,
            chain_flushed: false,
            bad: 0,
        })
    }

    /// The next placed frame (pts in samples of the video), none at the end.
    fn next(&mut self, job: &Job, tb: Rational) -> JobResult<Option<frame::Audio>> {
        let mut out = frame::Audio::empty();
        let mut decoded = frame::Audio::empty();
        let mut packet = Packet::empty();
        loop {
            job.check()?;
            if self.convert.pull(&mut out) {
                let pts = rescale(out.pts().unwrap_or(0), self.convert_tb, tb);
                let placed = self.base.saturating_add(pts.saturating_sub(self.start));
                if placed >= self.end || placed < 0 {
                    continue;
                }
                out.set_pts(Some(placed));
                return Ok(Some(out));
            }
            if self.chain_flushed {
                return Ok(None);
            }
            if self.decoder.receive_frame(&mut decoded).is_ok() {
                let ts = decoded.timestamp();
                decoded.set_pts(ts);
                if decoded.channel_layout().is_empty() {
                    decoded.set_channel_layout(self.layout);
                }
                match self.convert.push(Some(&decoded)) {
                    Ok(()) | Err(ff::Error::Eof) => {}
                    Err(err) => return Err(JobError::BadInput(format!("a sound frame: {err}"))),
                }
                continue;
            }
            if self.decoder_flushed {
                let _ = self.convert.push(None);
                self.chain_flushed = true;
                continue;
            }
            if self.input_done {
                let _ = self.decoder.send_eof();
                self.decoder_flushed = true;
                continue;
            }
            match packet.read(&mut self.input) {
                Ok(()) => {
                    if packet.stream() == self.index {
                        match self.decoder.send_packet(&packet) {
                            Ok(()) => {}
                            Err(ff::Error::InvalidData) => self.bad += 1,
                            Err(err) => return Err(job.ff(JobError::BadInput, "decoding the sound", err)),
                        }
                    }
                }
                Err(ff::Error::Eof) => self.input_done = true,
                Err(ff::Error::InvalidData) => self.bad += 1,
                Err(err) => return Err(job.ff(JobError::BadInput, "reading the sound", err)),
            }
            if self.bad > MAX_BAD {
                return Err(JobError::BadInput("a sound segment is corrupt".to_string()));
            }
        }
    }
}

/// The sound's files read one after another, as far as the picture needs.
struct Sound {
    sources: Vec<MixSource>,
    next: usize,
    reader: Option<MixReader>,
    unreadable: usize,
}

impl Sound {
    fn new(sources: Vec<MixSource>) -> Sound {
        Sound {
            sources,
            next: 0,
            reader: None,
            unreadable: 0,
        }
    }

    /// The sound pushed until `until_ms` (or the files' end).
    fn pump(
        &mut self,
        job: &Job,
        files: &JobFiles,
        out: &mut AudioOut,
        octx: &mut Output,
        until_ms: u64,
    ) -> JobResult<()> {
        let until = out.samples_of(until_ms);
        while out.pushed < until {
            let Some(reader) = self.reader.as_mut() else {
                let Some(source) = self.sources.get(self.next).cloned() else {
                    return Ok(());
                };
                self.next += 1;
                match MixReader::open(job, files, &source, out) {
                    Ok(reader) => self.reader = Some(reader),
                    Err(err @ (JobError::Cancelled | JobError::Refused(_))) => return Err(err),
                    Err(err) => {
                        warn!(
                            "job {}: sound segment {} of period {} was not read: {err}",
                            job.id, source.place.1, source.place.0
                        );
                        self.unreadable += 1;
                    }
                }
                continue;
            };
            match reader.next(job, out.tb) {
                Ok(Some(frame)) => out.push(&frame, octx)?,
                Ok(None) => self.reader = None,
                Err(JobError::Cancelled) => return Err(JobError::Cancelled),
                Err(err) => {
                    warn!("job {}: a sound segment stopped: {err}", job.id);
                    self.unreadable += 1;
                    self.reader = None;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "compose_tests.rs"]
mod tests;
