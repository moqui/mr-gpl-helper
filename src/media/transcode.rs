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

//! `transcode`: a file made into another by a preset ([`super::presets`]). The best video stream (not cover art) and
//! the best audio stream each go decoder → filter chain → encoder → muxer:
//!
//! - video: the trim (`trim`, `setpts`), the turn the display matrix asks for, an admin's filter, `scale` into the
//!   box (never up, sides even), the encoder's pixel format, square pixels;
//! - audio: the trim (`atrim`, `asetpts`), `loudnorm` where the preset has it, an admin's filter, `aresample` and
//!   `aformat` to the encoder's rate, layout and sample format, in frames of the encoder's size.
//!
//! A start is sought to the keyframe before it and the trim filters cut exactly; reading stops once every stream is
//! past the end. The muxer writes through the output's own file handle (custom I/O), so an MP4 is written without
//! `faststart` (its index at the end; browsers read it with a range request). The cancel flag is checked between
//! packets and frames, and stops reads inside FFmpeg too; the temporary output is removed on any error.

use ff::codec::capabilities::Capabilities as CodecCaps;
use ff::format::context::{Input, Output, StreamIo};
use ff::{codec, encoder, format, frame, media, ChannelLayout, Dictionary, Packet, Rational};
use ffmpeg_next as ff;
use moqui_media::proto::{Encoded, Preset, Transcode};

use super::av::{self, Chain};
use super::files::JobFiles;
use super::job::{Job, JobError, JobResult};
use super::picture;
use super::presets::{self, AudioSpec, Context, VideoSpec};

/// How far past the trim's end a stream is read before it counts as done (frames come out of order).
const END_MARGIN_MS: u64 = 1000;

pub fn run(job: &mut Job, files: &JobFiles, request: &Transcode, context: &Context) -> JobResult<Encoded> {
    if request.preset == Preset::Poster {
        return picture::poster(job, files, request);
    }
    let spec = presets::spec(&request.preset, &request.params, context)?;
    let mut output = files.create_output(&request.output, job.id)?;
    let mut input = av::open_job_input(job, files, &request.input)?;
    let video_index = spec
        .video
        .as_ref()
        .and_then(|_| av::best_stream(&input, media::Type::Video));
    let audio_index = spec
        .audio
        .as_ref()
        .and_then(|_| av::best_stream(&input, media::Type::Audio));
    match (&spec.video, &spec.audio, video_index, audio_index) {
        (_, _, None, None) => {
            return Err(JobError::BadInput(
                "the input has no stream this preset makes an output from".to_string(),
            ))
        }
        (Some(_), None, None, _) => return Err(JobError::BadInput("the input has no video stream".to_string())),
        _ => {}
    }
    let duration = av::duration_ms(&input);
    let selected: Vec<usize> = video_index.into_iter().chain(audio_index).collect();
    let trim = Trim::new(&request.params, duration, shared_start_us(&input, &selected))?;
    let total_ms = duration.map(|total| {
        trim.end_ms
            .map_or(total, |end| end.min(total))
            .saturating_sub(trim.start_ms)
    });
    if trim.start_ms > 0 {
        let ts = i64::try_from(trim.start_ms.saturating_mul(1000)).unwrap_or(i64::MAX);
        let _ = input.seek(ts, ..ts);
    }

    let file = output
        .take_file()
        .ok_or_else(|| JobError::Internal("an output's file was already taken".to_string()))?;
    let io = StreamIo::from_write_seek(file)
        .map_err(|err| JobError::Internal(format!("an output could not be wrapped: {err}")))?;
    let mut octx = format::output_to_stream(io, None, Some(&spec.muxer))
        .map_err(|_| JobError::NotAvailable("this build has no muxer for the preset's container".to_string()))?;
    let global_header = octx.format().flags().contains(format::Flags::GLOBAL_HEADER);

    let mut video = match (&spec.video, video_index) {
        (Some(video_spec), Some(index)) => Some(VideoPipe::new(
            &input,
            index,
            video_spec,
            &trim,
            &mut octx,
            global_header,
            job.threads(),
        )?),
        _ => None,
    };
    let mut audio = match (&spec.audio, audio_index) {
        (Some(audio_spec), Some(index)) => Some(AudioPipe::new(
            &input,
            index,
            audio_spec,
            &trim,
            &mut octx,
            global_header,
            job.threads(),
        )?),
        _ => None,
    };
    // The muxer's own options last, so no other names its protocols: it writes through the helper's handle and may
    // open nothing (a segmenting or playlist muxer is not among the admin's containers either).
    let mut muxer_options = spec.muxer_options.clone();
    muxer_options.push(("protocol_whitelist".to_string(), "none".to_string()));
    octx.write_header_with(dictionary(&muxer_options))
        .map_err(|err| JobError::Internal(format!("the muxer's header: {err}")))?;
    for pipe in [video.as_mut().map(|v| &mut v.out), audio.as_mut().map(|a| &mut a.out)]
        .into_iter()
        .flatten()
    {
        pipe.stream_time_base = octx
            .stream(pipe.stream)
            .map_or(pipe.encoder_time_base, |stream| stream.time_base());
    }

    let mut packet = Packet::empty();
    let mut bad = 0u32;
    loop {
        job.check()?;
        let video_done = video.as_ref().is_none_or(|pipe| pipe.out.done);
        let audio_done = audio.as_ref().is_none_or(|pipe| pipe.out.done);
        if video_done && audio_done {
            break;
        }
        match packet.read(&mut input) {
            Ok(()) => {
                let index = packet.stream();
                if let Some(pipe) = video.as_mut().filter(|pipe| pipe.out.index == index && !pipe.out.done) {
                    pipe.packet(job, &packet, &mut octx, total_ms)?;
                } else if let Some(pipe) = audio.as_mut().filter(|pipe| pipe.out.index == index && !pipe.out.done) {
                    pipe.packet(job, &packet, &mut octx, total_ms)?;
                }
                job.hold();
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
    if let Some(pipe) = video.as_mut() {
        pipe.finish(job, &mut octx)?;
    }
    if let Some(pipe) = audio.as_mut() {
        pipe.finish(job, &mut octx)?;
    }
    let written = video.as_ref().map_or(0, |pipe| pipe.out.frames) + audio.as_ref().map_or(0, |pipe| pipe.out.frames);
    if written == 0 {
        return Err(JobError::BadInput("nothing of the input was decoded".to_string()));
    }
    octx.write_trailer()
        .map_err(|err| JobError::Internal(format!("the muxer's trailer: {err}")))?;
    drop(octx);
    let bytes = output.commit()?;
    let duration_ms = [
        video.as_ref().and_then(|p| p.out.end_ms),
        audio.as_ref().and_then(|p| p.out.end_ms),
    ]
    .into_iter()
    .flatten()
    .max();
    Ok(Encoded {
        job: job.id,
        output: request.output.clone(),
        bytes,
        duration_ms,
        width: video.as_ref().map(|pipe| pipe.width),
        height: video.as_ref().map(|pipe| pipe.height),
        container: spec.container.clone(),
        video_codec: video.as_ref().map(|pipe| pipe.out.codec.clone()),
        audio_codec: audio.as_ref().map(|pipe| pipe.out.codec.clone()),
    })
}

/// The part of the input kept, and where the output's time starts.
struct Trim {
    start_ms: u64,
    end_ms: Option<u64>,
    /// The first timestamp of the streams made, the earliest of them, in microseconds: every stream is shifted by
    /// this one start, so the offset between sound and picture is kept.
    base_us: i64,
}

/// A trim longer than this (over a hundred days) is no end at all.
const MAX_TRIM_MS: u64 = 100 * 24 * 3600 * 1000;

impl Trim {
    /// The parameters' trim held to the input's duration where it says: an end past it is the end, a start at or past
    /// it is bad input.
    fn new(params: &moqui_media::proto::TranscodeParams, duration: Option<u64>, base_us: i64) -> JobResult<Trim> {
        let limit = duration.unwrap_or(MAX_TRIM_MS).min(MAX_TRIM_MS);
        let start_ms = params.start_ms.unwrap_or(0);
        if start_ms > 0 && start_ms >= limit {
            return Err(JobError::BadInput("the trim starts after the input ends".to_string()));
        }
        let end_ms = params.end_ms.filter(|end| *end < limit);
        Ok(Trim {
            start_ms,
            end_ms,
            base_us,
        })
    }

    /// The trim filter (`trim` or `atrim`) and the shift of the timestamps to the output's start, ending with a comma.
    fn filter(&self, name: &str, setpts: &str) -> String {
        let base = self.base_us as f64 / 1_000_000.0;
        let start = base + self.start_ms as f64 / 1000.0;
        let mut parts = Vec::new();
        if self.start_ms > 0 {
            parts.push(format!("start={start:.6}"));
        }
        if let Some(end) = self.end_ms {
            parts.push(format!("end={:.6}", base + end as f64 / 1000.0));
        }
        let shift = format!("{setpts}=PTS-({start:.6})/TB,");
        if parts.is_empty() {
            shift
        } else {
            format!("{name}={},{shift}", parts.join(":"))
        }
    }
}

/// The earliest first timestamp of these streams, in microseconds (0 when none says).
fn shared_start_us(input: &Input, streams: &[usize]) -> i64 {
    streams
        .iter()
        .filter_map(|&index| input.stream(index))
        .filter(|stream| stream.start_time() != ff::ffi::AV_NOPTS_VALUE)
        .map(|stream| rescale(stream.start_time(), stream.time_base(), Rational::new(1, 1_000_000)))
        .min()
        .unwrap_or(0)
}

fn dictionary(options: &[(String, String)]) -> Dictionary<'static> {
    let mut dictionary = Dictionary::new();
    for (key, value) in options {
        dictionary.set(key, value);
    }
    dictionary
}

/// An encoder's options: its threads, then the preset's (an admin's preset may set its own threads).
fn encoder_options(threads: usize, options: &[(String, String)]) -> Dictionary<'static> {
    let mut all = vec![("threads".to_string(), threads.max(1).to_string())];
    all.extend(options.iter().cloned());
    dictionary(&all)
}

/// Rescales a timestamp between time bases.
fn rescale(ts: i64, from: Rational, to: Rational) -> i64 {
    if from.denominator() == 0 || to.numerator() == 0 {
        return ts;
    }
    let num = i128::from(ts) * i128::from(from.numerator()) * i128::from(to.denominator());
    let den = i128::from(from.denominator()) * i128::from(to.numerator());
    i64::try_from(num / den).unwrap_or(ts)
}

/// What both pipes keep: the input stream, the output stream, where they are.
struct Out {
    /// The input stream's index and its time base and first timestamp.
    index: usize,
    time_base: Rational,
    start: i64,
    /// The output stream's index; the encoder's and the muxer's time bases.
    stream: usize,
    encoder_time_base: Rational,
    stream_time_base: Rational,
    codec: String,
    /// Past the trim's end.
    done: bool,
    end_ms: Option<u64>,
    frames: u64,
    trim_start: u64,
    trim_end: Option<u64>,
}

impl Out {
    fn new(input: &Input, index: usize, trim: &Trim) -> JobResult<Out> {
        let stream = input
            .stream(index)
            .ok_or_else(|| JobError::Internal("a stream disappeared".to_string()))?;
        let time_base = stream.time_base();
        Ok(Out {
            index,
            time_base,
            start: rescale(trim.base_us, Rational::new(1, 1_000_000), time_base),
            stream: 0,
            encoder_time_base: Rational::new(1, 1000),
            stream_time_base: Rational::new(1, 1000),
            codec: String::new(),
            done: false,
            end_ms: None,
            frames: 0,
            trim_start: trim.start_ms,
            trim_end: trim.end_ms,
        })
    }

    /// A decoded frame's time from the output's start: progress, and past the trim's end.
    fn seen(&mut self, job: &mut Job, ts: Option<i64>, total_ms: Option<u64>) {
        if let Some(ts) = ts {
            let ms = av::ms(ts.saturating_sub(self.start), self.time_base);
            job.progress(ms.saturating_sub(self.trim_start), total_ms);
            if self.trim_end.is_some_and(|end| ms > end.saturating_add(END_MARGIN_MS)) {
                self.done = true;
            }
        }
    }

    /// Packets out of an encoder into the muxer.
    fn drain(&mut self, encoder: &mut encoder::Encoder, octx: &mut Output) -> JobResult<()> {
        let mut packet = Packet::empty();
        while encoder.receive_packet(&mut packet).is_ok() {
            if let Some(pts) = packet.pts() {
                let end = av::ms(pts.saturating_add(packet.duration()), self.encoder_time_base);
                self.end_ms = Some(self.end_ms.map_or(end, |known| known.max(end)));
            }
            packet.set_stream(self.stream);
            packet.rescale_ts(self.encoder_time_base, self.stream_time_base);
            packet
                .write_interleaved(octx)
                .map_err(|err| JobError::Internal(format!("the muxer: {err}")))?;
        }
        Ok(())
    }
}

fn open_encoder(name: &str) -> JobResult<ff::Codec> {
    ff::encoder::find_by_name(name).ok_or_else(|| JobError::NotAvailable(format!("this build has no {name} encoder")))
}

struct VideoPipe {
    out: Out,
    decoder: ff::decoder::Video,
    chain: Chain,
    encoder: encoder::Video,
    width: u32,
    height: u32,
}

impl VideoPipe {
    fn new(
        input: &Input,
        index: usize,
        spec: &VideoSpec,
        trim: &Trim,
        octx: &mut Output,
        global_header: bool,
        threads: usize,
    ) -> JobResult<VideoPipe> {
        let mut out = Out::new(input, index, trim)?;
        let decoder = av::video_decoder(input, index, threads)?;
        let rotation = av::stream_rotation(input, index);
        let (w, h) = if rotation == 90 || rotation == 270 {
            (decoder.height(), decoder.width())
        } else {
            (decoder.width(), decoder.height())
        };
        let (box_w, box_h) = if spec.box_turns && h > w {
            (spec.max_height, spec.max_width)
        } else {
            (spec.max_width, spec.max_height)
        };
        let (width, height) = av::fit(w, h, box_w, box_h);
        let codec = open_encoder(&spec.encoder)?;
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
        let pixel_name = pixel
            .descriptor()
            .map(|descriptor| descriptor.name())
            .unwrap_or("yuv420p");
        let admin = spec
            .filter
            .as_ref()
            .map_or(String::new(), |filter| format!("{filter},"));
        let chain_spec = format!(
            "{}{}{admin}scale=w={width}:h={height}:flags=bicubic,format={pixel_name},setsar=1",
            trim.filter("trim", "setpts"),
            av::rotation_filters(rotation),
        );
        let time_base = out.time_base;
        let mut chain = Chain::video(&decoder, time_base, &chain_spec)
            .map_err(|err| JobError::Internal(format!("the video's filters: {err}")))?;
        let encoder_time_base = chain.time_base();
        let frame_rate = input
            .stream(index)
            .map(|stream| stream.avg_frame_rate())
            .filter(|rate| rate.numerator() > 0 && rate.denominator() > 0);

        let mut context = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .map_err(|err| JobError::Internal(format!("the video encoder: {err}")))?;
        context.set_width(width);
        context.set_height(height);
        context.set_format(pixel);
        context.set_time_base(encoder_time_base);
        // The input's rate, which rate control uses; not with an admin's filter, which may change it (`fps`), and a
        // rate other than the frames' makes libvpx refuse them.
        if spec.filter.is_none() {
            context.set_frame_rate(frame_rate);
        }
        context.set_bit_rate(spec.bit_rate.unwrap_or(0));
        if global_header {
            context.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let encoder = context
            .open_with(encoder_options(threads, &spec.options))
            .map_err(|err| JobError::NotAvailable(format!("the video encoder would not open: {err}")))?;
        let mut stream = octx
            .add_stream(codec)
            .map_err(|err| JobError::Internal(format!("the muxer's video stream: {err}")))?;
        stream.set_parameters(&encoder);
        stream.set_time_base(encoder_time_base);
        out.stream = stream.index();
        out.encoder_time_base = encoder_time_base;
        out.codec = codec.id().name().to_string();
        Ok(VideoPipe {
            out,
            decoder,
            chain,
            encoder,
            width,
            height,
        })
    }

    fn packet(&mut self, job: &mut Job, packet: &Packet, octx: &mut Output, total_ms: Option<u64>) -> JobResult<()> {
        match self.decoder.send_packet(packet) {
            Ok(()) | Err(ff::Error::InvalidData) => {}
            Err(err) => return Err(job.ff(JobError::BadInput, "decoding the video", err)),
        }
        self.frames(job, octx, total_ms)
    }

    fn frames(&mut self, job: &mut Job, octx: &mut Output, total_ms: Option<u64>) -> JobResult<()> {
        let mut decoded = frame::Video::empty();
        while self.decoder.receive_frame(&mut decoded).is_ok() {
            job.check()?;
            let ts = decoded.timestamp();
            self.out.seen(job, ts, total_ms);
            decoded.set_pts(ts);
            match self.chain.push(Some(&decoded)) {
                Ok(()) => {}
                // The trim's end: the chain takes no more.
                Err(ff::Error::Eof) => {
                    self.out.done = true;
                    return self.encode(octx);
                }
                Err(err) => return Err(JobError::BadInput(format!("a video frame: {err}"))),
            }
            self.encode(octx)?;
        }
        Ok(())
    }

    fn encode(&mut self, octx: &mut Output) -> JobResult<()> {
        let mut filtered = frame::Video::empty();
        while self.chain.pull(&mut filtered) {
            filtered.set_kind(ff::picture::Type::None);
            self.encoder
                .send_frame(&filtered)
                .map_err(|err| JobError::Internal(format!("the video encoder: {err}")))?;
            self.out.frames += 1;
            self.out.drain(&mut self.encoder, octx)?;
        }
        Ok(())
    }

    fn finish(&mut self, job: &mut Job, octx: &mut Output) -> JobResult<()> {
        let _ = self.decoder.send_eof();
        self.frames(job, octx, None)?;
        match self.chain.push(None) {
            Ok(()) | Err(ff::Error::Eof) => {}
            Err(err) => return Err(JobError::Internal(format!("the video's filters: {err}"))),
        }
        self.encode(octx)?;
        self.encoder
            .send_eof()
            .map_err(|err| JobError::Internal(format!("the video encoder: {err}")))?;
        self.out.drain(&mut self.encoder, octx)
    }
}

struct AudioPipe {
    out: Out,
    decoder: ff::decoder::Audio,
    chain: Chain,
    encoder: encoder::Audio,
    layout: ChannelLayout,
    chain_time_base: Rational,
}

impl AudioPipe {
    fn new(
        input: &Input,
        index: usize,
        spec: &AudioSpec,
        trim: &Trim,
        octx: &mut Output,
        global_header: bool,
        threads: usize,
    ) -> JobResult<AudioPipe> {
        let mut out = Out::new(input, index, trim)?;
        let decoder = av::audio_decoder(input, index, threads)?;
        let codec = open_encoder(&spec.encoder)?;
        let audio_codec = codec
            .audio()
            .map_err(|_| JobError::Internal("a preset's audio encoder is not one".to_string()))?;
        let rates: Vec<u32> = audio_codec
            .rates()
            .map(|rates| rates.filter_map(|rate| u32::try_from(rate).ok()).collect())
            .unwrap_or_default();
        let wanted = spec.rate.unwrap_or(decoder.rate());
        let rate = if rates.is_empty() || rates.contains(&wanted) {
            wanted
        } else {
            rates
                .iter()
                .copied()
                .min_by_key(|rate| rate.abs_diff(wanted))
                .unwrap_or(48_000)
        };
        let rate = if rate == 0 { 48_000 } else { rate };
        let (layout, layout_name) = if spec.mono || decoder.channels() <= 1 {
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
        let mut chain_spec = trim.filter("atrim", "asetpts");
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

        let mut context = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .map_err(|err| JobError::Internal(format!("the audio encoder: {err}")))?;
        let encoder_time_base = Rational::new(1, i32::try_from(rate).unwrap_or(48_000));
        context.set_rate(i32::try_from(rate).unwrap_or(48_000));
        context.set_channel_layout(layout);
        context.set_format(sample);
        context.set_time_base(encoder_time_base);
        if let Some(bit_rate) = spec.bit_rate {
            context.set_bit_rate(bit_rate);
        }
        if global_header {
            context.set_flags(codec::Flags::GLOBAL_HEADER);
        }
        let encoder = context
            .open_with(encoder_options(threads, &spec.options))
            .map_err(|err| JobError::NotAvailable(format!("the audio encoder would not open: {err}")))?;
        let mut chain = Chain::audio(&decoder, out.time_base, &chain_spec)
            .map_err(|err| JobError::Internal(format!("the sound's filters: {err}")))?;
        if !codec.capabilities().contains(CodecCaps::VARIABLE_FRAME_SIZE) && encoder.frame_size() > 0 {
            chain.set_frame_size(encoder.frame_size());
        }
        let chain_time_base = chain.time_base();
        let mut stream = octx
            .add_stream(codec)
            .map_err(|err| JobError::Internal(format!("the muxer's audio stream: {err}")))?;
        stream.set_parameters(&encoder);
        stream.set_time_base(encoder_time_base);
        out.stream = stream.index();
        out.encoder_time_base = encoder_time_base;
        out.codec = codec.id().name().to_string();
        let input_layout = av::layout_of(decoder.channel_layout(), decoder.channels());
        Ok(AudioPipe {
            out,
            decoder,
            chain,
            encoder,
            layout: input_layout,
            chain_time_base,
        })
    }

    fn packet(&mut self, job: &mut Job, packet: &Packet, octx: &mut Output, total_ms: Option<u64>) -> JobResult<()> {
        match self.decoder.send_packet(packet) {
            Ok(()) | Err(ff::Error::InvalidData) => {}
            Err(err) => return Err(job.ff(JobError::BadInput, "decoding the sound", err)),
        }
        self.frames(job, octx, total_ms)
    }

    fn frames(&mut self, job: &mut Job, octx: &mut Output, total_ms: Option<u64>) -> JobResult<()> {
        let mut decoded = frame::Audio::empty();
        while self.decoder.receive_frame(&mut decoded).is_ok() {
            job.check()?;
            let ts = decoded.timestamp();
            self.out.seen(job, ts, total_ms);
            decoded.set_pts(ts);
            if decoded.channel_layout().is_empty() {
                decoded.set_channel_layout(self.layout);
            }
            match self.chain.push(Some(&decoded)) {
                Ok(()) => {}
                // The trim's end: the chain takes no more.
                Err(ff::Error::Eof) => {
                    self.out.done = true;
                    return self.encode(octx);
                }
                Err(err) => return Err(JobError::BadInput(format!("a sound frame: {err}"))),
            }
            self.encode(octx)?;
        }
        Ok(())
    }

    fn encode(&mut self, octx: &mut Output) -> JobResult<()> {
        let mut filtered = frame::Audio::empty();
        while self.chain.pull(&mut filtered) {
            let pts = filtered
                .pts()
                .map(|pts| rescale(pts, self.chain_time_base, self.out.encoder_time_base));
            filtered.set_pts(pts);
            self.encoder
                .send_frame(&filtered)
                .map_err(|err| JobError::Internal(format!("the audio encoder: {err}")))?;
            self.out.frames += 1;
            self.out.drain(&mut self.encoder, octx)?;
        }
        Ok(())
    }

    fn finish(&mut self, job: &mut Job, octx: &mut Output) -> JobResult<()> {
        let _ = self.decoder.send_eof();
        self.frames(job, octx, None)?;
        match self.chain.push(None) {
            Ok(()) | Err(ff::Error::Eof) => {}
            Err(err) => return Err(JobError::Internal(format!("the sound's filters: {err}"))),
        }
        self.encode(octx)?;
        self.encoder
            .send_eof()
            .map_err(|err| JobError::Internal(format!("the audio encoder: {err}")))?;
        self.out.drain(&mut self.encoder, octx)
    }
}
