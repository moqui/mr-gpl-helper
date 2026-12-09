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

//! FFmpeg as the helper uses it, through ffmpeg-next's safe API alone.
//!
//! - **Inputs** ([`open_input`]): FFmpeg reads only the helper's [`InputFile`] (custom I/O); it is given no path, its
//!   protocol list names none (`protocol_whitelist=none`: a demuxer that would open another URL, a playlist's entry or
//!   a mov data reference, is refused), its demuxers are [`DEMUXERS`] (`format_whitelist`), the decoders its probe may
//!   use are [`DECODERS`] (`codec_whitelist`), and mov's data references are off (`enable_drefs=0`). These hold in
//!   every build: the static one has nothing else, and with `system-ffmpeg` they are what holds a full FFmpeg.
//! - **Decoders** ([`open_decoder`]): only those of [`DECODERS`]. No hardware decoding (it needs unsafe calls).
//! - **Filter chains** ([`Chain`]): one buffer source, a chain of the helper's own filters, one sink. No user text
//!   reaches a filter string; an admin's filter is checked by [`check_admin_filter`].
//! - **What the build has** ([`Capabilities`]): the decoders and encoders found by name, for the hello.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};

use ff::codec::packet::side_data::Type as SideDataType;
use ff::format::context::{Input, StreamIo};
use ff::{codec, decoder, filter, format, frame, media, Dictionary, Rational};
use ffmpeg_next as ff;

use super::files::{InputFile, JobFiles};
use super::job::{Job, JobError, JobResult};

/// The demuxers an input may be read by, by FFmpeg's names (`format_whitelist`): what people upload (MP4, MOV, M4A
/// and 3GP; MKV and WebM; AVI; WMV and WMA; Ogg; WAV; AIFF; CAF; MP3; FLAC; ADTS AAC; AMR; MPEG-TS and MPEG-PS; raw
/// MPEG video) and the PNG pictures the server composes. No playlist (hls, concat), no image sequence.
pub const DEMUXERS: &str =
    "mov,matroska,webm,avi,asf,ogg,wav,aiff,caf,mp3,flac,aac,amr,amrnb,amrwb,mpegts,mpeg,mpegvideo,png_pipe";

/// The decoders a job may use, by FFmpeg's decoder names (configure's `msmpeg4v3`, `adpcm_g722` and `adpcm_g726` are
/// the decoders `msmpeg4`, `g722` and `g726`): those scripts/build-ffmpeg.sh builds.
pub const DECODERS: &[&str] = &[
    "h264",
    "hevc",
    "vp8",
    "vp9",
    "libdav1d",
    "mpeg1video",
    "mpeg2video",
    "mpeg4",
    "msmpeg4v2",
    "msmpeg4",
    "h263",
    "mjpeg",
    "png",
    "wmv1",
    "wmv2",
    "wmv3",
    "vc1",
    "aac",
    "ac3",
    "eac3",
    "mp3",
    "mp3float",
    "mp2",
    "mp2float",
    "opus",
    "vorbis",
    "flac",
    "alac",
    "amrnb",
    "amrwb",
    "wmav1",
    "wmav2",
    "wmapro",
    "gsm_ms",
    "g722",
    "g726",
    "adpcm_ima_wav",
    "adpcm_ima_qt",
    "adpcm_ms",
    "pcm_s16le",
    "pcm_s16be",
    "pcm_s24le",
    "pcm_s24be",
    "pcm_s32le",
    "pcm_s32be",
    "pcm_f32le",
    "pcm_f32be",
    "pcm_f64le",
    "pcm_f64be",
    "pcm_u8",
    "pcm_s8",
    "pcm_alaw",
    "pcm_mulaw",
];

/// The software encoders a preset or an admin's preset may use, by FFmpeg's names.
pub const ENCODERS: &[&str] = &[
    "libvpx",
    "libvpx-vp9",
    "libsvtav1",
    "libopus",
    "libmp3lame",
    "pcm_s16le",
    "pcm_mulaw",
    "pcm_alaw",
    "mjpeg",
    "png",
    "libx264",
    "aac",
];

/// Hardware H.264 encoders that take ordinary frames, with the acceleration that allows each (the hello's
/// `hwaccel`). Used only by a build with the `h264` feature. VAAPI's encoder needs hardware frames (unsafe calls) and
/// is not among them.
pub const HW_ENCODERS: &[(&str, &str)] = &[("videotoolbox", "h264_videotoolbox"), ("cuda", "h264_nvenc")];

/// The filters an admin's preset may name: those that change a picture or a sound in place and read nothing else.
/// No source (`movie`, `amovie`, `color`), nothing that takes a file name, nothing that changes the picture's size
/// (the box parameters do that, and the encoder is opened at the size the helper works out), nothing that never ends
/// (`apad`).
pub const ADMIN_FILTERS: &[&str] = &[
    "format",
    "fps",
    "setsar",
    "setdar",
    "hflip",
    "vflip",
    "bwdif",
    "null",
    "aresample",
    "aformat",
    "loudnorm",
    "volume",
    "anull",
];

static INIT: Once = Once::new();

/// FFmpeg started once, its log quiet (or errors only when verbose): its own lines are not bounded by the helper's
/// log and would only repeat what a job's error says.
pub fn init(verbose: bool) {
    INIT.call_once(|| {
        if let Err(err) = ff::init() {
            crate::error!("FFmpeg did not start: {err}");
        }
        ff::log::set_level(if verbose {
            ff::log::Level::Error
        } else {
            ff::log::Level::Quiet
        });
    });
}

/// The FFmpeg linked: its release when the build found it (build.rs), else libavcodec's version.
pub fn ffmpeg_version() -> String {
    match option_env!("MR_FFMPEG_VERSION") {
        Some(version) if !version.is_empty() => version.to_string(),
        _ => {
            let v = codec::version();
            format!("libavcodec {}.{}.{}", v >> 16, (v >> 8) & 0xff, v & 0xff)
        }
    }
}

// ---- Inputs ----

/// An input opened through the helper's own file handle, held to [`DEMUXERS`] and no protocol. `cancel` is also
/// FFmpeg's interrupt callback, so a cancel reaches its own loops, not only its reads.
pub fn open_input(file: InputFile, cancel: Arc<AtomicBool>) -> JobResult<Input> {
    let io = StreamIo::from_read_seek(file)
        .map_err(|err| JobError::Internal(format!("an input could not be wrapped: {err}")))?;
    let mut options = Dictionary::new();
    options.set("protocol_whitelist", "none");
    options.set("format_whitelist", DEMUXERS);
    options.set("codec_whitelist", &DECODERS.join(","));
    options.set("enable_drefs", "0");
    let flag = cancel.clone();
    format::input_from_stream_with_interrupt(io, None, Some(options), move || flag.load(Ordering::Relaxed)).map_err(
        |err| {
            if cancel.load(Ordering::Relaxed) {
                JobError::Cancelled
            } else {
                input_error(err)
            }
        },
    )
}

/// A job's input checked, opened by the helper and handed to FFmpeg.
pub fn open_job_input(job: &Job, files: &JobFiles, path: &str) -> JobResult<Input> {
    let file = files.open_input(path, job.cancel_flag())?;
    open_input(file, job.cancel_flag())
}

/// An FFmpeg error while opening or reading an input: its fixed text, never what the file holds.
pub fn input_error(err: ff::Error) -> JobError {
    JobError::BadInput(format!("not media this helper reads: {err}"))
}

/// The media time of a stream timestamp, in milliseconds (negative times are 0).
pub fn ms(ts: i64, time_base: Rational) -> u64 {
    if time_base.denominator() == 0 {
        return 0;
    }
    let ms = i128::from(ts) * i128::from(time_base.numerator()) * 1000 / i128::from(time_base.denominator());
    u64::try_from(ms.max(0)).unwrap_or(u64::MAX)
}

/// The input's duration in milliseconds, when it says.
pub fn duration_ms(input: &Input) -> Option<u64> {
    let duration = input.duration();
    (duration > 0).then(|| ms(duration, Rational::new(1, ff::ffi::AV_TIME_BASE)))
}

/// A stream's first timestamp, in its time base (0 when it does not say).
pub fn start_of(stream: &format::stream::Stream) -> i64 {
    let start = stream.start_time();
    if start == ff::ffi::AV_NOPTS_VALUE {
        0
    } else {
        start
    }
}

/// The best stream of a kind that is not an attached picture (cover art), and its index.
pub fn best_stream(input: &Input, kind: media::Type) -> Option<usize> {
    let best = input.streams().best(kind)?;
    if kind == media::Type::Video && best.disposition().contains(format::stream::Disposition::ATTACHED_PIC) {
        return input
            .streams()
            .find(|stream| {
                stream.parameters().medium() == kind
                    && !stream.disposition().contains(format::stream::Disposition::ATTACHED_PIC)
            })
            .map(|stream| stream.index());
    }
    Some(best.index())
}

/// The most pixels of a decoded picture (`max_pixels`): 64 MP, as the image module's limit.
pub const MAX_PIXELS: u64 = 64 * 1024 * 1024;

/// The most threads a decoder or an encoder of a job is given, whatever the hello asks.
pub const MAX_THREADS: usize = 16;

/// The threads a job's decoders and encoders use: the hello's (`media@threads`), at most [`MAX_THREADS`]; when it
/// says none, as many as the machine has, at most 4.
pub fn job_threads(asked: Option<u32>) -> usize {
    match asked {
        Some(threads) => usize::try_from(threads).unwrap_or(MAX_THREADS).clamp(1, MAX_THREADS),
        None => std::thread::available_parallelism().map_or(1, |n| n.get()).min(4),
    }
}

/// A decoder for a stream, when it is one of [`DECODERS`]: `threads` threads, pictures of at most [`MAX_PIXELS`].
pub fn open_decoder(input: &Input, index: usize, threads: usize) -> JobResult<decoder::Opened> {
    let stream = input
        .stream(index)
        .ok_or_else(|| JobError::Internal("a stream disappeared".to_string()))?;
    let parameters = stream.parameters();
    let id = parameters.id();
    let Some(codec) = decoder::find(id).filter(|codec| DECODERS.contains(&codec.name())) else {
        return Err(JobError::Unsupported(format!("no decoder for {}", id.name())));
    };
    let context = codec::context::Context::from_parameters(parameters)
        .map_err(|err| JobError::BadInput(format!("a stream's parameters: {err}")))?;
    let mut options = Dictionary::new();
    options.set("threads", &threads.max(1).to_string());
    options.set("max_pixels", &MAX_PIXELS.to_string());
    context
        .decoder()
        .open_as_with(codec, options)
        .map_err(|err| JobError::BadInput(format!("a stream could not be decoded: {err}")))
}

/// A video stream's decoder, refused as bad input when it does not say its pixel format or size (a filter chain and
/// FFmpeg's names need both).
pub fn video_decoder(input: &Input, index: usize, threads: usize) -> JobResult<decoder::Video> {
    let decoder = open_decoder(input, index, threads)?
        .video()
        .map_err(|err| JobError::BadInput(format!("the video stream: {err}")))?;
    if decoder.format() == format::Pixel::None || decoder.width() == 0 || decoder.height() == 0 {
        return Err(JobError::BadInput(
            "the video stream has no pixel format or size".to_string(),
        ));
    }
    Ok(decoder)
}

/// An audio stream's decoder, refused as bad input when it does not say its sample format, rate or channels.
pub fn audio_decoder(input: &Input, index: usize, threads: usize) -> JobResult<decoder::Audio> {
    let decoder = open_decoder(input, index, threads)?
        .audio()
        .map_err(|err| JobError::BadInput(format!("the audio stream: {err}")))?;
    if sample_name(decoder.format()).is_none() || decoder.rate() == 0 || decoder.channels() == 0 {
        return Err(JobError::BadInput(
            "the audio stream has no sample format, rate or channels".to_string(),
        ));
    }
    Ok(decoder)
}

/// A sample format's name; none for `None` (whose name FFmpeg answers with a null pointer).
pub fn sample_name(sample: format::Sample) -> Option<&'static str> {
    (sample != format::Sample::None).then(|| sample.name())
}

/// Degrees clockwise a video stream is shown turned, from its display matrix: 0, 90, 180 or 270.
pub fn stream_rotation(input: &Input, index: usize) -> i32 {
    input
        .stream(index)
        .and_then(|stream| {
            stream
                .side_data()
                .find(|data| data.kind() == SideDataType::DisplayMatrix)
                .and_then(|data| display_rotation(data.data()))
        })
        .unwrap_or(0)
}

/// The clockwise turn a display matrix (nine 16.16 and 2.30 fixed-point numbers, native byte order) asks for, as
/// FFmpeg's own tools read it (`-round(av_display_rotation_get)`), to the nearest quarter turn.
pub fn display_rotation(matrix: &[u8]) -> Option<i32> {
    if matrix.len() < 36 {
        return None;
    }
    let at = |i: usize| -> f64 {
        let bytes = [matrix[i * 4], matrix[i * 4 + 1], matrix[i * 4 + 2], matrix[i * 4 + 3]];
        f64::from(i32::from_ne_bytes(bytes)) / 65536.0
    };
    let (scale0, scale1) = (at(0).hypot(at(3)), at(1).hypot(at(4)));
    if scale0 == 0.0 || scale1 == 0.0 {
        return None;
    }
    let degrees = (at(1) / scale1).atan2(at(0) / scale0).to_degrees();
    let quarter = (degrees / 90.0).round() as i32;
    Some(quarter.rem_euclid(4) * 90)
}

/// The filters that turn a picture by `rotation` degrees clockwise, ending with a comma, or nothing.
pub fn rotation_filters(rotation: i32) -> &'static str {
    match rotation {
        90 => "transpose=clock,",
        180 => "hflip,vflip,",
        270 => "transpose=cclock,",
        _ => "",
    }
}

/// The size a picture of `width` x `height` (already turned) takes inside a box, its aspect kept, never larger than
/// it is, each side even (and at least 2).
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (f64::from(max_width) / w).min(f64::from(max_height) / h).min(1.0);
    let even = |side: f64| ((side * scale).round() as u32 / 2 * 2).max(2);
    (even(w), even(h))
}

// ---- Filter chains ----

/// One buffer source (`in`), the helper's chain, one sink (`out`).
pub struct Chain {
    graph: filter::Graph,
}

impl Chain {
    /// A video chain for frames like the decoder's, in `time_base`.
    pub fn video(decoder: &decoder::Video, time_base: Rational, spec: &str) -> Result<Chain, ff::Error> {
        if decoder.format() == format::Pixel::None || decoder.width() == 0 || decoder.height() == 0 {
            return Err(ff::Error::InvalidData);
        }
        let aspect = decoder.aspect_ratio();
        let (num, den) = if aspect.numerator() > 0 && aspect.denominator() > 0 {
            (aspect.numerator(), aspect.denominator())
        } else {
            (1, 1)
        };
        let args = format!(
            "video_size={}x{}:pix_fmt={}:time_base={}/{}:pixel_aspect={num}/{den}",
            decoder.width(),
            decoder.height(),
            ff::ffi::AVPixelFormat::from(decoder.format()) as i32,
            time_base.numerator(),
            time_base.denominator().max(1),
        );
        Chain::new("buffer", "buffersink", &args, spec)
    }

    /// An audio chain for frames like the decoder's, in `time_base`.
    pub fn audio(decoder: &decoder::Audio, time_base: Rational, spec: &str) -> Result<Chain, ff::Error> {
        let Some(sample) = sample_name(decoder.format()) else {
            return Err(ff::Error::InvalidData);
        };
        if decoder.rate() == 0 || decoder.channels() == 0 {
            return Err(ff::Error::InvalidData);
        }
        let args = format!(
            "time_base={}/{}:sample_rate={}:sample_fmt={sample}:channel_layout=0x{:x}",
            time_base.numerator(),
            time_base.denominator().max(1),
            decoder.rate(),
            layout_of(decoder.channel_layout(), decoder.channels()).bits(),
        );
        Chain::new("abuffer", "abuffersink", &args, spec)
    }

    /// An audio chain for frames the helper made itself: `rate`, `sample` (FFmpeg's name), `layout`, in `time_base`.
    pub fn audio_of(
        time_base: Rational,
        rate: u32,
        sample: &str,
        layout: ff::ChannelLayout,
        spec: &str,
    ) -> Result<Chain, ff::Error> {
        if rate == 0 || layout.is_empty() {
            return Err(ff::Error::InvalidData);
        }
        let args = format!(
            "time_base={}/{}:sample_rate={rate}:sample_fmt={sample}:channel_layout=0x{:x}",
            time_base.numerator(),
            time_base.denominator().max(1),
            layout.bits(),
        );
        Chain::new("abuffer", "abuffersink", &args, spec)
    }

    fn new(source: &str, sink: &str, args: &str, spec: &str) -> Result<Chain, ff::Error> {
        let mut graph = filter::Graph::new();
        let find = |name: &str| filter::find(name).ok_or(ff::Error::FilterNotFound);
        graph.add(&find(source)?, "in", args)?;
        graph.add(&find(sink)?, "out", "")?;
        graph.output("in", 0)?.input("out", 0)?.parse(spec)?;
        graph.validate()?;
        Ok(Chain { graph })
    }

    /// Frames of this many samples from the sink (an audio encoder without variable frame sizes).
    pub fn set_frame_size(&mut self, samples: u32) {
        if let Some(mut out) = self.graph.get("out") {
            out.sink().set_frame_size(samples);
        }
    }

    /// The time base of the sink's frames.
    pub fn time_base(&mut self) -> Rational {
        self.graph.get("out").map_or(Rational::new(1, 1000), |out| {
            let mut out = out;
            out.sink().time_base()
        })
    }

    /// A frame in, or the end (`None`).
    pub fn push(&mut self, frame: Option<&frame::Frame>) -> Result<(), ff::Error> {
        let mut source = self.graph.get("in").ok_or(ff::Error::Bug)?;
        let mut source = source.source();
        match frame {
            Some(frame) => source.add(frame),
            None => source.flush(),
        }
    }

    /// The next frame out, if one is ready.
    pub fn pull(&mut self, frame: &mut frame::Frame) -> bool {
        match self.graph.get("out") {
            Some(mut out) => out.sink().frame(frame).is_ok(),
            None => false,
        }
    }
}

/// A frame's channel layout, or the usual one for its channels when it has none.
pub fn layout_of(layout: ff::ChannelLayout, channels: u16) -> ff::ChannelLayout {
    if layout.is_empty() || layout.bits() == 0 {
        ff::ChannelLayout::default(i32::from(channels.max(1)))
    } else {
        layout
    }
}

/// An admin's filter, as a plain chain of [`ADMIN_FILTERS`]: no labels, no second chain, no instance names, no quoting
/// or escapes (FFmpeg's parser would read a quoted part as something else than this check sees), no filter outside
/// the list.
pub fn check_admin_filter(spec: &str) -> Result<(), &'static str> {
    if !spec
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_=:.,-+/".contains(c))
    {
        return Err("an admin's filter has a character it may not use (quotes, escapes, labels, spaces)");
    }
    for part in spec.split(',') {
        let name = part.split('=').next().unwrap_or("");
        if name.is_empty() {
            return Err("an admin's filter has an empty part");
        }
        if !ADMIN_FILTERS.contains(&name) {
            return Err("an admin's filter names a filter it may not use");
        }
    }
    Ok(())
}

// ---- What the build has ----

/// The decoders and encoders this build has, by FFmpeg's names.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    pub decoders: Vec<String>,
    pub encoders: Vec<String>,
}

impl Capabilities {
    pub fn find() -> Capabilities {
        let present = |names: &[&str], find: fn(&str) -> Option<ff::Codec>| -> Vec<String> {
            names
                .iter()
                .filter(|name| find(name).is_some())
                .map(|name| name.to_string())
                .collect()
        };
        Capabilities {
            decoders: present(DECODERS, decoder::find_by_name),
            encoders: present(ENCODERS, ff::encoder::find_by_name),
        }
    }

    pub fn encodes(&self, name: &str) -> bool {
        self.encoders.iter().any(|known| known == name)
    }
}

/// A video encoder opens and encodes a frame: how a hardware encoder is found working.
pub fn encoder_works(name: &str) -> bool {
    let Some(codec) = ff::encoder::find_by_name(name) else {
        return false;
    };
    let Ok(mut context) = codec::context::Context::new_with_codec(codec).encoder().video() else {
        return false;
    };
    let (width, height) = (256, 256);
    context.set_width(width);
    context.set_height(height);
    context.set_format(format::Pixel::YUV420P);
    context.set_time_base(Rational::new(1, 25));
    context.set_bit_rate(1_000_000);
    let Ok(mut encoder) = context.open() else {
        return false;
    };
    let mut picture = frame::Video::new(format::Pixel::YUV420P, width, height);
    for plane in 0..3 {
        picture.data_mut(plane).fill(if plane == 0 { 16 } else { 128 });
    }
    picture.set_pts(Some(0));
    if encoder.send_frame(&picture).is_err() || encoder.send_eof().is_err() {
        return false;
    }
    let mut packet = ff::Packet::empty();
    encoder.receive_packet(&mut packet).is_ok()
}

/// A muxer this build has, by name: tried on a buffer in memory.
pub fn has_muxer(name: &str) -> bool {
    if name.is_empty() || name.contains('\0') {
        return false;
    }
    let Ok(io) = StreamIo::from_write_seek(std::io::Cursor::new(Vec::<u8>::new())) else {
        return false;
    };
    format::output_to_stream(io, None, Some(name)).is_ok()
}

#[cfg(test)]
#[path = "av_tests.rs"]
mod tests;
