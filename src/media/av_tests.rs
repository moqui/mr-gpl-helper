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

/// A display matrix as av_display_rotation_set writes it for a turn of `angle` degrees clockwise.
fn matrix(angle: f64) -> Vec<u8> {
    let radians = -angle.to_radians();
    let (c, s) = (radians.cos(), radians.sin());
    let fixed = |v: f64| (v * 65536.0).round() as i32;
    let values = [fixed(c), fixed(-s), 0, fixed(s), fixed(c), 0, 0, 0, 1 << 30];
    values.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

#[test]
fn a_display_matrix_reads_as_a_clockwise_quarter_turn() {
    // As FFmpeg's tools read it (ffmpeg's `-display_rotation 90`, counter-clockwise, writes the matrix of -90).
    assert_eq!(display_rotation(&matrix(0.0)), Some(0));
    assert_eq!(display_rotation(&matrix(90.0)), Some(90));
    assert_eq!(display_rotation(&matrix(180.0)), Some(180));
    assert_eq!(display_rotation(&matrix(-90.0)), Some(270));
    assert_eq!(display_rotation(&matrix(88.0)), Some(90));
    assert_eq!(display_rotation(&[0u8; 20]), None);
    assert_eq!(display_rotation(&[0u8; 36]), None);
}

#[test]
fn rotation_filters_turn_the_picture() {
    assert_eq!(rotation_filters(0), "");
    assert_eq!(rotation_filters(90), "transpose=clock,");
    assert_eq!(rotation_filters(180), "hflip,vflip,");
    assert_eq!(rotation_filters(270), "transpose=cclock,");
}

#[test]
fn a_picture_fits_its_box_with_even_sides_never_larger() {
    assert_eq!(fit(1920, 1080, 320, 320), (320, 180));
    assert_eq!(fit(1080, 1920, 320, 320), (180, 320));
    assert_eq!(fit(160, 120, 1920, 1080), (160, 120));
    assert_eq!(fit(161, 121, 1920, 1080), (160, 120));
    assert_eq!(fit(1000, 3, 100, 100), (100, 2));
    assert_eq!(fit(0, 0, 100, 100), (2, 2));
}

#[test]
fn an_admins_filter_is_one_chain_of_the_listed_filters() {
    assert!(check_admin_filter("hflip").is_ok());
    assert!(check_admin_filter("fps=30,bwdif").is_ok());
    assert!(check_admin_filter("volume=0.5").is_ok());
    for refused in [
        "movie=/etc/passwd",
        "amovie=x.wav",
        "hflip,movie=x",
        "[in]hflip[out]",
        "hflip;vflip",
        "scale=10:10",
        "subtitles=x.srt",
        "drawtext=textfile=/etc/passwd",
        "apad",
        "hflip,,vflip",
        "",
        "null@x'=movie=/etc/passwd',hflip",
        "hflip@a",
        "volume=0.5\\,movie",
        "hflip, vflip",
    ] {
        assert!(check_admin_filter(refused).is_err(), "{refused}");
    }
}

#[test]
fn milliseconds_of_a_timestamp() {
    assert_eq!(ms(90_000, Rational::new(1, 90_000)), 1000);
    assert_eq!(ms(-5, Rational::new(1, 1000)), 0);
    assert_eq!(ms(5, Rational::new(1, 0)), 0);
    assert_eq!(ms(i64::MAX, Rational::new(1, 1)), u64::MAX);
}

#[test]
fn the_build_has_what_the_presets_use() {
    init(false);
    let caps = Capabilities::find();
    for encoder in ["libvpx-vp9", "libopus", "libmp3lame", "pcm_s16le", "mjpeg"] {
        assert!(caps.encodes(encoder), "{encoder}");
    }
    assert!(has_muxer("webm") && has_muxer("ogg") && has_muxer("mp3") && has_muxer("wav"));
    assert!(!has_muxer("hls") && !has_muxer("image2pipe-nonesuch") && !has_muxer("we\0bm"));
    // Every decoder listed is in the build, by the name it is found by.
    for decoder in DECODERS {
        assert!(caps.decoders.iter().any(|known| known == decoder), "{decoder}");
    }
    // No hardware encoder is tried here: a build without one says so.
    assert!(!encoder_works("nonesuch"));
}

#[test]
fn decoders_are_bounded() {
    assert!((1..=4).contains(&job_threads(None)));
    assert_eq!(job_threads(Some(2)), 2);
    assert_eq!(job_threads(Some(256)), MAX_THREADS);
    assert_eq!(sample_name(format::Sample::None), None);
    assert_eq!(
        sample_name(format::Sample::I16(format::sample::Type::Packed)),
        Some("s16")
    );
}
