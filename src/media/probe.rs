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

//! `probe`: what a file is. Every string from the file (tags, chapter titles, languages) has its control characters
//! made spaces and is cut to the protocol's bounds; the lists are cut to theirs, and the answer is fitted to a line
//! (`Probed::fit`).

use std::collections::BTreeMap;

use ff::format::context::Input;
use ff::{codec, format, media, Rational};
use ffmpeg_next as ff;
use moqui_media::proto::{
    Chapter, MediaInfo, Probe, Probed, StreamInfo, StreamKind, MAX_CHAPTERS, MAX_CODEC, MAX_NAME, MAX_STREAMS,
    MAX_TAGS, MAX_TAG_VALUE,
};

use super::av;
use super::files::JobFiles;
use super::job::{clean, Job, JobResult};

pub fn run(job: &mut Job, files: &JobFiles, probe: &Probe) -> JobResult<Probed> {
    job.progress(0, None);
    let input = av::open_job_input(job, files, &probe.input)?;
    job.check()?;
    Ok(Probed {
        job: job.id,
        info: info(&input),
    }
    .fit())
}

/// What an opened input is.
pub fn info(input: &Input) -> MediaInfo {
    let mut info = MediaInfo {
        container: clean(input.format().name(), MAX_NAME),
        duration_ms: av::duration_ms(input),
        bit_rate: u64::try_from(input.bit_rate()).ok().filter(|rate| *rate > 0),
        ..MediaInfo::default()
    };
    for stream in input.streams().take(MAX_STREAMS) {
        let attached = stream.disposition().contains(format::stream::Disposition::ATTACHED_PIC);
        info.cover_art |= attached;
        info.streams.push(stream_info(input, &stream));
    }
    info.tags = tags(input.metadata().iter());
    for chapter in input.chapters().take(MAX_CHAPTERS) {
        let base = chapter.time_base();
        let start_ms = av::ms(chapter.start(), base);
        let end_ms = av::ms(chapter.end(), base).max(start_ms);
        let title = chapter.metadata().get("title").map(|title| clean(title, MAX_TAG_VALUE));
        info.chapters.push(Chapter {
            start_ms,
            end_ms,
            title,
        });
    }
    info
}

fn stream_info(input: &Input, stream: &format::stream::Stream) -> StreamInfo {
    let parameters = stream.parameters();
    let medium = parameters.medium();
    let kind = match medium {
        media::Type::Video => StreamKind::Video,
        media::Type::Audio => StreamKind::Audio,
        media::Type::Subtitle => StreamKind::Subtitle,
        media::Type::Attachment => StreamKind::Attachment,
        _ => StreamKind::Data,
    };
    let mut info = StreamInfo {
        index: u32::try_from(stream.index()).unwrap_or(u32::MAX),
        kind,
        codec: clean(parameters.id().name(), MAX_CODEC),
        bit_rate: u64::try_from(parameters.bit_rate()).ok().filter(|rate| *rate > 0),
        duration_ms: (stream.duration() > 0).then(|| av::ms(stream.duration(), stream.time_base())),
        language: stream
            .metadata()
            .get("language")
            .map(|language| clean(language, MAX_NAME))
            .filter(|language| !language.is_empty() && language != "und"),
        ..StreamInfo::default()
    };
    // Sizes, rates and channels through a decoder context made from the parameters (not opened): ffmpeg-next has no
    // getters on the parameters themselves.
    if let Ok(context) = codec::context::Context::from_parameters(parameters) {
        match medium {
            media::Type::Video => {
                if let Ok(video) = context.decoder().video() {
                    info.width = Some(video.width()).filter(|side| *side > 0 && *side <= 65_535);
                    info.height = Some(video.height()).filter(|side| *side > 0 && *side <= 65_535);
                }
                let rotation = av::stream_rotation(input, stream.index());
                info.rotation = (rotation != 0).then_some(rotation);
                info.frame_rate = frame_rate(stream.avg_frame_rate()).or_else(|| frame_rate(stream.rate()));
            }
            media::Type::Audio => {
                if let Ok(audio) = context.decoder().audio() {
                    info.sample_rate = Some(audio.rate()).filter(|rate| *rate > 0 && *rate <= 768_000);
                    info.channels = Some(u32::from(audio.channels())).filter(|count| *count > 0 && *count <= 64);
                }
            }
            _ => {}
        }
    }
    info
}

fn frame_rate(rate: Rational) -> Option<f64> {
    if rate.numerator() <= 0 || rate.denominator() <= 0 {
        return None;
    }
    let fps = f64::from(rate.numerator()) / f64::from(rate.denominator());
    (fps.is_finite() && fps > 0.0 && fps <= 1000.0).then_some(fps)
}

/// A file's tags: keys lowercase, at most [`MAX_TAGS`]; a key that is empty or too long is passed over.
pub fn tags<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> BTreeMap<String, String> {
    let mut tags = BTreeMap::new();
    for (key, value) in pairs {
        if tags.len() >= MAX_TAGS {
            break;
        }
        let key = key.to_lowercase();
        if key.is_empty() || key.len() > MAX_NAME || key.chars().any(char::is_control) {
            continue;
        }
        tags.insert(key, clean(value, MAX_TAG_VALUE));
    }
    tags
}
