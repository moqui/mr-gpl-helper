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

//! What each preset makes ([`Spec`]), and the admin's presets the hello brings, checked against the build.
//!
//! | Preset | Made as |
//! | --- | --- |
//! | `web-video` | WebM: VP9 (libvpx-vp9, constant quality crf 32, `deadline=good`, `cpu-used=5`, row threads), at most 1920 x 1080 (1080 x 1920 upright), and Opus 96 kb/s, 48 kHz. With `web_format` `mp4` and a build with H.264 and AAC: MP4, H.264 (libx264 `veryfast` crf 23, or a hardware encoder the hello allows) and AAC 128 kb/s. |
//! | `web-audio` | MP3 (LAME, VBR quality 4), or M4A (AAC 128 kb/s, an MP4) with `web_format` `mp4` and AAC in the build. |
//! | `voice-ogg` | Ogg Opus, mono, 48 kHz, 32 kb/s (`application=voip`), loudness made even (EBU R128, `loudnorm`). |
//! | `phone-wav` | WAV, 16-bit PCM, mono, at `sample_rate` (8 kHz by default), loudness made even. |
//! | `poster` | One frame as a JPEG, at most 1920 on its longest side ([`super::picture::poster`]). |
//! | `admin:<name>` | The admin's container, codecs, options and filter, from the hello. |
//!
//! The parameters a preset takes: a box (`max_width`, `max_height`; never scaled up), `video_kbps` and `audio_kbps`
//! (a bit rate in place of the preset's quality), a trim (`start_ms`, `end_ms`), `web_format`, `sample_rate`, and
//! `loudness` (EBU R128 for `web-audio`; the voice presets always have it).
//!
//! **An admin's preset** is accepted at the hello when its muxer and encoders are in this build, its encoders of the
//! right kind, and its filter a plain chain of [`super::av::ADMIN_FILTERS`]; one that is not is left out of the
//! hello's presets and logged by name. Its container is one of [`ADMIN_CONTAINERS`], and no option's name may say it
//! names a file ([`file_option`]). Its options go to FFmpeg through dictionaries, never a command line: a name
//! ending `:v` to the video encoder, `:a` to the audio encoder, any other to both encoders and the muxer (each takes
//! the options it knows). The filter applies to the video when the preset has a video codec, else to the sound.

use moqui_media::proto::{AdminPreset, Preset, TranscodeParams, WebFormat};

use super::av::{self, Capabilities};
use super::job::{JobError, JobResult};

/// The loudness filter of the voice presets: EBU R128, one pass.
pub const LOUDNORM: &str = "loudnorm=I=-16:TP=-1.5:LRA=11";

/// What a transcode makes.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    /// FFmpeg's muxer.
    pub muxer: String,
    /// The container as the answer names it.
    pub container: String,
    pub video: Option<VideoSpec>,
    pub audio: Option<AudioSpec>,
    pub muxer_options: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoSpec {
    pub encoder: String,
    /// The pixel format, by FFmpeg's name; none for the encoder's first.
    pub pixel: Option<String>,
    pub options: Vec<(String, String)>,
    /// Bits a second; none for the encoder's quality mode.
    pub bit_rate: Option<usize>,
    /// The box, before the picture is turned: the preset's own box is for a landscape picture and turns with an
    /// upright one; a box from the parameters is taken as it is.
    pub max_width: u32,
    pub max_height: u32,
    pub box_turns: bool,
    /// An admin's filter, checked.
    pub filter: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioSpec {
    pub encoder: String,
    /// The rate; none to keep the input's where the encoder takes it.
    pub rate: Option<u32>,
    pub mono: bool,
    pub options: Vec<(String, String)>,
    pub bit_rate: Option<usize>,
    pub loudnorm: bool,
    pub filter: Option<String>,
}

/// What the presets may use: the build's encoders, the hardware H.264 encoder allowed and working, the admin's presets
/// accepted.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub caps: Capabilities,
    pub hw_h264: Option<String>,
    pub admin: Vec<AdminPreset>,
    /// The threads a job's decoders and encoders use ([`super::av::job_threads`]).
    pub threads: usize,
}

impl Context {
    /// The presets on the hello: the built-ins and the admin's accepted.
    pub fn preset_names(&self) -> Vec<String> {
        Preset::BUILT_IN
            .iter()
            .map(Preset::name)
            .chain(
                self.admin
                    .iter()
                    .map(|preset| Preset::Admin(preset.name.clone()).name()),
            )
            .collect()
    }

    fn h264(&self) -> Option<String> {
        self.hw_h264
            .clone()
            .or_else(|| self.caps.encodes("libx264").then(|| "libx264".to_string()))
    }
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn kbps(value: Option<u32>) -> Option<usize> {
    value.map(|kbps| kbps as usize * 1000)
}

fn need(context: &Context, encoder: &str) -> JobResult<()> {
    if context.caps.encodes(encoder) {
        Ok(())
    } else {
        Err(JobError::NotAvailable(format!("this build has no {encoder} encoder")))
    }
}

/// The spec of a preset with its parameters. `poster` is not made here.
pub fn spec(preset: &Preset, params: &TranscodeParams, context: &Context) -> JobResult<Spec> {
    let mp4 = params.web_format == Some(WebFormat::Mp4);
    let video_box = |w: u32, h: u32| -> (u32, u32, bool) {
        match (params.max_width, params.max_height) {
            (None, None) => (w, h, true),
            (width, height) => (width.unwrap_or(w).min(w), height.unwrap_or(h).min(h), false),
        }
    };
    Ok(match preset {
        Preset::WebVideo if mp4 => {
            let encoder = context
                .h264()
                .ok_or_else(|| JobError::NotAvailable("this build has no H.264 encoder".to_string()))?;
            need(context, "aac")?;
            let (max_width, max_height, box_turns) = video_box(1920, 1080);
            let (options, bit_rate) = if encoder == "libx264" {
                let options = if params.video_kbps.is_some() {
                    pairs(&[("preset", "veryfast")])
                } else {
                    pairs(&[("preset", "veryfast"), ("crf", "23")])
                };
                (options, kbps(params.video_kbps))
            } else {
                (Vec::new(), Some(kbps(params.video_kbps).unwrap_or(4_000_000)))
            };
            Spec {
                muxer: "mp4".to_string(),
                container: "mp4".to_string(),
                video: Some(VideoSpec {
                    encoder,
                    pixel: Some("yuv420p".to_string()),
                    options,
                    bit_rate,
                    max_width,
                    max_height,
                    box_turns,
                    filter: None,
                }),
                audio: Some(AudioSpec {
                    encoder: "aac".to_string(),
                    rate: Some(48_000),
                    mono: false,
                    options: Vec::new(),
                    bit_rate: Some(kbps(params.audio_kbps).unwrap_or(128_000)),
                    loudnorm: params.loudness,
                    filter: None,
                }),
                muxer_options: Vec::new(),
            }
        }
        Preset::WebVideo => {
            need(context, "libvpx-vp9")?;
            need(context, "libopus")?;
            let (max_width, max_height, box_turns) = video_box(1920, 1080);
            let mut options = pairs(&[("deadline", "good"), ("cpu-used", "5"), ("row-mt", "1"), ("crf", "32")]);
            if params.video_kbps.is_none() {
                // Constant quality: libvpx-vp9 takes a bit rate of 0 with crf.
                options.push(("b".to_string(), "0".to_string()));
            }
            Spec {
                muxer: "webm".to_string(),
                container: "webm".to_string(),
                video: Some(VideoSpec {
                    encoder: "libvpx-vp9".to_string(),
                    pixel: Some("yuv420p".to_string()),
                    options,
                    bit_rate: kbps(params.video_kbps),
                    max_width,
                    max_height,
                    box_turns,
                    filter: None,
                }),
                audio: Some(opus(params, false, 96_000, false)),
                muxer_options: Vec::new(),
            }
        }
        Preset::WebAudio if mp4 => {
            need(context, "aac")?;
            Spec {
                muxer: "mp4".to_string(),
                container: "mp4".to_string(),
                video: None,
                audio: Some(AudioSpec {
                    encoder: "aac".to_string(),
                    rate: None,
                    mono: false,
                    options: Vec::new(),
                    bit_rate: Some(kbps(params.audio_kbps).unwrap_or(128_000)),
                    loudnorm: params.loudness,
                    filter: None,
                }),
                muxer_options: Vec::new(),
            }
        }
        Preset::WebAudio => {
            need(context, "libmp3lame")?;
            let (options, bit_rate) = match params.audio_kbps {
                Some(_) => (Vec::new(), kbps(params.audio_kbps)),
                // VBR quality 4 (`-q:a 4`): global_quality is the quality times FF_QP2LAMBDA (118).
                None => (pairs(&[("flags", "+qscale"), ("global_quality", "472")]), None),
            };
            Spec {
                muxer: "mp3".to_string(),
                container: "mp3".to_string(),
                video: None,
                audio: Some(AudioSpec {
                    encoder: "libmp3lame".to_string(),
                    rate: None,
                    mono: false,
                    options,
                    bit_rate,
                    loudnorm: params.loudness,
                    filter: None,
                }),
                muxer_options: Vec::new(),
            }
        }
        Preset::VoiceOgg => {
            need(context, "libopus")?;
            Spec {
                muxer: "ogg".to_string(),
                container: "ogg".to_string(),
                video: None,
                audio: Some(opus(params, true, 32_000, true)),
                muxer_options: Vec::new(),
            }
        }
        Preset::PhoneWav => {
            need(context, "pcm_s16le")?;
            Spec {
                muxer: "wav".to_string(),
                container: "wav".to_string(),
                video: None,
                audio: Some(AudioSpec {
                    encoder: "pcm_s16le".to_string(),
                    rate: Some(params.sample_rate.unwrap_or(8_000)),
                    mono: true,
                    options: Vec::new(),
                    bit_rate: None,
                    loudnorm: true,
                    filter: None,
                }),
                muxer_options: Vec::new(),
            }
        }
        Preset::Poster => return Err(JobError::Internal("a poster is a picture, not a transcode".to_string())),
        Preset::Admin(name) => {
            let admin = context
                .admin
                .iter()
                .find(|preset| preset.name == *name)
                .ok_or_else(|| JobError::Unsupported("no admin preset of that name was accepted".to_string()))?;
            admin_spec(admin, params)
        }
    })
}

fn opus(params: &TranscodeParams, mono: bool, default_bps: usize, voice: bool) -> AudioSpec {
    AudioSpec {
        encoder: "libopus".to_string(),
        rate: Some(48_000),
        mono,
        options: if voice {
            pairs(&[("application", "voip")])
        } else {
            Vec::new()
        },
        bit_rate: Some(kbps(params.audio_kbps).unwrap_or(default_bps)),
        loudnorm: voice || params.loudness,
        filter: None,
    }
}

/// An admin's options split by where they go: the video encoder, the audio encoder, the muxer.
type SplitOptions = (Vec<(String, String)>, Vec<(String, String)>, Vec<(String, String)>);

fn split_options(admin: &AdminPreset) -> SplitOptions {
    let (mut video, mut audio, mut muxer) = (Vec::new(), Vec::new(), Vec::new());
    for (key, value) in &admin.options {
        if let Some(name) = key.strip_suffix(":v") {
            video.push((name.to_string(), value.clone()));
        } else if let Some(name) = key.strip_suffix(":a") {
            audio.push((name.to_string(), value.clone()));
        } else {
            video.push((key.clone(), value.clone()));
            audio.push((key.clone(), value.clone()));
            muxer.push((key.clone(), value.clone()));
        }
    }
    (video, audio, muxer)
}

fn admin_spec(admin: &AdminPreset, params: &TranscodeParams) -> Spec {
    let (video_options, audio_options, muxer_options) = split_options(admin);
    let filter = admin.filter.clone().filter(|filter| !filter.trim().is_empty());
    let video = admin.video_codec.as_ref().map(|encoder| VideoSpec {
        encoder: encoder.clone(),
        pixel: None,
        options: video_options,
        bit_rate: kbps(params.video_kbps),
        max_width: params.max_width.unwrap_or(moqui_media::proto::MAX_SIDE),
        max_height: params.max_height.unwrap_or(moqui_media::proto::MAX_SIDE),
        box_turns: false,
        filter: filter.clone(),
    });
    let audio_filter = if video.is_some() { None } else { filter };
    let audio = admin.audio_codec.as_ref().map(|encoder| AudioSpec {
        encoder: encoder.clone(),
        rate: params.sample_rate,
        mono: false,
        options: audio_options,
        bit_rate: kbps(params.audio_kbps),
        loudnorm: params.loudness,
        filter: audio_filter,
    });
    Spec {
        muxer: admin.container.clone(),
        container: admin.container.clone(),
        video,
        audio,
        muxer_options,
    }
}

/// The containers an admin's preset may name: muxers that write one file through the helper's handle. No segmenting
/// or playlist muxer (`segment`, `hls`, `dash`), no `tee`, no image sequence (`image2`): those open files of their own.
pub const ADMIN_CONTAINERS: &[&str] = &["webm", "matroska", "mp4", "ipod", "mov", "ogg", "opus", "mp3", "wav"];

/// Words that mark an option able to name, read or write a file (`passlogfile`, `stats`, `x264-params`,
/// `dump_extra`, `protocol_whitelist`, an encryption `key`): an admin's option whose name has one is refused.
const FILE_OPTION_WORDS: &[&str] = &[
    "file", "path", "dump", "log", "stats", "list", "url", "params", "opts", "key",
];

/// An admin's option name that may name or write a file, or open up what the helper holds closed.
pub fn file_option(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let name = name.split(':').next().unwrap_or("");
    FILE_OPTION_WORDS.iter().any(|word| name.contains(word))
}

/// Why an admin's preset cannot be made by this build, or nothing.
pub fn check_admin(admin: &AdminPreset, caps: &Capabilities) -> Result<(), &'static str> {
    if admin.video_codec.is_none() && admin.audio_codec.is_none() {
        return Err("it names no codec");
    }
    if !ADMIN_CONTAINERS.contains(&admin.container.as_str()) {
        return Err("its container is not one an admin's preset may name");
    }
    if admin.options.keys().any(|key| file_option(key)) {
        return Err("an option may name or write a file (file, path, log, stats, params, opts, key and the like)");
    }
    if !av::has_muxer(&admin.container) {
        return Err("its container is not a muxer of this build");
    }
    for (codec, video) in [(&admin.video_codec, true), (&admin.audio_codec, false)] {
        let Some(codec) = codec else {
            continue;
        };
        if !caps.encodes(codec) {
            return Err("it names an encoder this build lacks");
        }
        let kind_ok = ffmpeg_next::encoder::find_by_name(codec).is_some_and(|found| {
            if video {
                found.is_video()
            } else {
                found.is_audio()
            }
        });
        if !kind_ok {
            return Err("an encoder is of the wrong kind");
        }
    }
    if let Some(filter) = admin.filter.as_deref().filter(|filter| !filter.trim().is_empty()) {
        av::check_admin_filter(filter)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "presets_tests.rs"]
mod tests;
