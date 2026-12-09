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

use std::collections::BTreeMap;

use moqui_media::proto::{AdminPreset, Preset, TranscodeParams, WebFormat};

use super::*;

fn context(encoders: &[&str]) -> Context {
    Context {
        caps: Capabilities {
            decoders: Vec::new(),
            encoders: encoders.iter().map(|name| name.to_string()).collect(),
        },
        hw_h264: None,
        admin: Vec::new(),
        threads: 1,
    }
}

const SHIPPED: &[&str] = &["libvpx", "libvpx-vp9", "libopus", "libmp3lame", "pcm_s16le", "mjpeg"];

#[test]
fn web_video_is_webm_unless_mp4_is_asked_and_built() {
    let shipped = context(SHIPPED);
    let spec = spec(&Preset::WebVideo, &TranscodeParams::default(), &shipped).unwrap();
    assert_eq!(spec.muxer, "webm");
    let video = spec.video.unwrap();
    assert_eq!(
        (
            video.encoder.as_str(),
            video.max_width,
            video.max_height,
            video.box_turns
        ),
        ("libvpx-vp9", 1920, 1080, true)
    );
    assert!(video.options.contains(&("crf".to_string(), "32".to_string())));
    assert_eq!(spec.audio.unwrap().encoder, "libopus");

    let mp4 = TranscodeParams {
        web_format: Some(WebFormat::Mp4),
        ..TranscodeParams::default()
    };
    assert!(matches!(
        spec_of(&Preset::WebVideo, &mp4, &shipped),
        Err(JobError::NotAvailable(_))
    ));
    let mut h264 = SHIPPED.to_vec();
    h264.extend(["libx264", "aac"]);
    let built = context(&h264);
    let spec = spec_of(&Preset::WebVideo, &mp4, &built).unwrap();
    assert_eq!(
        (spec.muxer.as_str(), spec.video.unwrap().encoder.as_str()),
        ("mp4", "libx264")
    );
    let with_hw = Context {
        hw_h264: Some("h264_videotoolbox".to_string()),
        ..built
    };
    assert_eq!(
        spec_of(&Preset::WebVideo, &mp4, &with_hw)
            .unwrap()
            .video
            .unwrap()
            .encoder,
        "h264_videotoolbox"
    );
}

fn spec_of(preset: &Preset, params: &TranscodeParams, context: &Context) -> JobResult<Spec> {
    spec(preset, params, context)
}

#[test]
fn a_box_and_bit_rates_from_the_parameters() {
    let params = TranscodeParams {
        max_height: Some(720),
        video_kbps: Some(800),
        audio_kbps: Some(64),
        ..TranscodeParams::default()
    };
    let spec = spec(&Preset::WebVideo, &params, &context(SHIPPED)).unwrap();
    let video = spec.video.unwrap();
    assert_eq!((video.max_width, video.max_height, video.box_turns), (1920, 720, false));
    assert_eq!(video.bit_rate, Some(800_000));
    assert!(!video.options.iter().any(|(key, _)| key == "b"));
    assert_eq!(spec.audio.unwrap().bit_rate, Some(64_000));
}

#[test]
fn the_voice_presets_even_their_loudness() {
    let shipped = context(SHIPPED);
    let voice = spec(&Preset::VoiceOgg, &TranscodeParams::default(), &shipped)
        .unwrap()
        .audio
        .unwrap();
    assert!(voice.loudnorm && voice.mono);
    assert_eq!((voice.rate, voice.bit_rate), (Some(48_000), Some(32_000)));
    let phone = spec(&Preset::PhoneWav, &TranscodeParams::default(), &shipped)
        .unwrap()
        .audio
        .unwrap();
    assert_eq!(
        (phone.encoder.as_str(), phone.rate, phone.loudnorm),
        ("pcm_s16le", Some(8_000), true)
    );
    let web = spec(&Preset::WebAudio, &TranscodeParams::default(), &shipped).unwrap();
    assert_eq!(web.muxer, "mp3");
    assert!(!web.audio.unwrap().loudnorm);
}

fn admin(options: &[(&str, &str)], filter: Option<&str>) -> AdminPreset {
    AdminPreset {
        name: "mine".to_string(),
        container: "webm".to_string(),
        video_codec: Some("libvpx".to_string()),
        audio_codec: Some("libopus".to_string()),
        options: options
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>(),
        filter: filter.map(str::to_string),
    }
}

#[test]
fn an_admins_options_go_where_their_suffix_says() {
    let preset = admin(
        &[("crf:v", "30"), ("b:a", "32000"), ("cluster_size_limit", "1000")],
        Some("hflip"),
    );
    let shipped = Context {
        admin: vec![preset],
        ..context(SHIPPED)
    };
    let spec = spec(
        &Preset::Admin("mine".to_string()),
        &TranscodeParams::default(),
        &shipped,
    )
    .unwrap();
    let video = spec.video.unwrap();
    let audio = spec.audio.unwrap();
    assert!(video.options.contains(&("crf".to_string(), "30".to_string())));
    assert!(!video.options.iter().any(|(key, _)| key == "b"));
    assert!(audio.options.contains(&("b".to_string(), "32000".to_string())));
    assert!(spec
        .muxer_options
        .contains(&("cluster_size_limit".to_string(), "1000".to_string())));
    assert!(video.options.iter().any(|(key, _)| key == "cluster_size_limit"));
    assert_eq!(video.filter.as_deref(), Some("hflip"));
    assert_eq!(audio.filter, None);
    assert!(matches!(
        spec_of(
            &Preset::Admin("other".to_string()),
            &TranscodeParams::default(),
            &shipped
        ),
        Err(JobError::Unsupported(_))
    ));
}

#[test]
fn an_admins_preset_is_held_to_the_build() {
    crate::media::av::init(false);
    let caps = Capabilities::find();
    assert!(check_admin(&admin(&[], None), &caps).is_ok());
    assert!(check_admin(&admin(&[], Some("movie=/etc/passwd")), &caps).is_err());
    let mut wrong_kind = admin(&[], None);
    wrong_kind.video_codec = Some("libopus".to_string());
    assert!(check_admin(&wrong_kind, &caps).is_err());
    let mut no_muxer = admin(&[], None);
    no_muxer.container = "hls".to_string();
    assert!(check_admin(&no_muxer, &caps).is_err());
    let mut nothing = admin(&[], None);
    nothing.video_codec = None;
    nothing.audio_codec = None;
    assert!(check_admin(&nothing, &caps).is_err());
}

#[test]
fn options_that_could_name_a_file_are_refused() {
    for key in [
        "passlogfile",
        "passlogfile:v",
        "stats",
        "x264-params",
        "x264opts",
        "x265-params",
        "dump_extra",
        "protocol_whitelist",
        "encryption_key",
        "hls_base_url",
        "svtav1-params",
        "LogLevel",
        "filename",
    ] {
        assert!(file_option(key), "{key}");
    }
    for key in [
        "crf:v",
        "b:a",
        "deadline",
        "cpu-used",
        "movflags",
        "preset:v",
        "g",
        "application",
    ] {
        assert!(!file_option(key), "{key}");
    }
    crate::media::av::init(false);
    let caps = Capabilities::find();
    for container in ["image2", "segment", "hls", "dash", "tee", "null"] {
        let mut preset = admin(&[], None);
        preset.container = container.to_string();
        assert!(check_admin(&preset, &caps).is_err(), "{container}");
    }
    assert!(check_admin(&admin(&[("passlogfile:v", "/tmp/x")], None), &caps).is_err());
}
