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

use moqui_media::proto::{Compose, JobDirs, Layout, Period, Preset, Segment, SegmentKind, TranscodeParams};

use super::*;

fn segment(name: &str, kind: SegmentKind, offset: u64, duration: u64) -> Segment {
    Segment {
        input: format!("/w/{name}"),
        kind,
        name: name.to_string(),
        start_offset_ms: offset,
        duration_ms: duration,
        label: Some(format!("/w/{name}-label.png")),
        avatar: Some(format!("/w/{name}-avatar.png")),
        participant: Some(name.trim_end_matches("-screen").trim_end_matches("-mic").to_string()),
    }
}

fn request(periods: Vec<Period>) -> Compose {
    Compose {
        dirs: JobDirs {
            inputs: vec![],
            work: "/w".to_string(),
            max_input_bytes: None,
        },
        periods,
        audio: None,
        width: 1280,
        height: 720,
        frame_rate: None,
        periods_file: None,
        preset: Preset::WebVideo,
        params: TranscodeParams::default(),
        output: "/w/out.webm".to_string(),
    }
}

fn rect(x: u32, y: u32, w: u32, h: u32) -> Rect {
    Rect { x, y, w, h }
}

#[test]
fn a_grid_fills_rows_and_centres_the_last() {
    let rects = layout(Layout::Grid, &[false; 3], 1280, 720);
    // two columns, two rows; the third tile centred on the second row
    assert_eq!(
        rects,
        vec![rect(0, 0, 640, 360), rect(640, 0, 640, 360), rect(320, 360, 640, 360)]
    );
    assert_eq!(layout(Layout::Grid, &[false], 1280, 720), vec![rect(0, 0, 1280, 720)]);
    for tile in layout(Layout::Grid, &[false; 16], 1282, 722) {
        assert!(
            tile.x % 2 == 0 && tile.y % 2 == 0 && tile.w % 2 == 0 && tile.h % 2 == 0,
            "{tile:?}"
        );
        assert!(tile.x + tile.w <= 1282 && tile.y + tile.h <= 722, "{tile:?}");
    }
}

#[test]
fn a_screen_share_is_large_with_the_cameras_in_a_strip() {
    let rects = layout(Layout::ScreenLarge, &[false, true, false, false], 1280, 720);
    assert_eq!(rects[1], rect(0, 0, 1024, 720));
    assert_eq!(rects[0], rect(1024, 0, 256, 240));
    assert_eq!(rects[2], rect(1024, 240, 256, 240));
    assert_eq!(rects[3], rect(1024, 480, 256, 240));
    // with no share, screen_large is a grid; a grid period lays a share as any tile
    assert_eq!(
        layout(Layout::ScreenLarge, &[false, false], 1280, 720),
        layout(Layout::Grid, &[false, false], 1280, 720)
    );
    assert_eq!(layout(Layout::Grid, &[false, true], 1280, 720)[1].w, 640);
}

#[test]
fn a_picture_fits_its_tile_either_way() {
    assert_eq!(fit_in(320, 180, 640, 360), (640, 360));
    assert_eq!(fit_in(1920, 1080, 256, 240), (256, 144));
    assert_eq!(fit_in(480, 640, 640, 360), (270, 360));
    assert_eq!(fit_in(1, 1, 2, 2), (2, 2));
}

#[test]
fn the_plan_groups_tiles_and_places_the_periods() {
    let periods = vec![
        Period {
            duration_ms: 4000,
            layout: Layout::Grid,
            segments: vec![
                segment("ann", SegmentKind::Camera, 0, 2000),
                segment("ann-mic", SegmentKind::Audio, 0, 4000),
                segment("bob", SegmentKind::Audio, 500, 3500),
                segment("ann", SegmentKind::Camera, 2500, 1500),
                segment("mix", SegmentKind::Mix, 0, 4000),
            ],
        },
        Period {
            duration_ms: 3000,
            layout: Layout::ScreenLarge,
            segments: vec![
                segment("ann", SegmentKind::Camera, 0, 3000),
                segment("ann-screen", SegmentKind::Screen, 100, 2900),
                segment("mix", SegmentKind::Mix, 20, 2980),
            ],
        },
    ];
    let request = request(periods);
    let plan = plan(&request).unwrap();
    assert_eq!(plan.total_ms, 7000);
    assert_eq!(plan.periods[1].start_ms, 4000);
    // ann's two camera cuts and her microphone are one tile, bob's microphone another (his card all along)
    let first = &plan.periods[0];
    assert_eq!(first.tiles.len(), 2);
    assert_eq!(first.tiles[0].segments, vec![0, 1, 3]);
    assert_eq!(first.tiles[1].segments, vec![2]);
    assert_eq!(first.tiles[1].avatar.as_deref(), Some("/w/bob-avatar.png"));
    assert_eq!(first.mix, vec![4]);
    // ann's share is its own tile, large
    let second = &plan.periods[1];
    assert_eq!(second.tiles.len(), 2);
    assert!(second.tiles[1].screen);
    assert_eq!(second.tiles[1].rect.w, 1024);
    // the sound in the order it starts, each placed in its period
    let mixes = mix_sources(&request, &plan);
    let placed: Vec<(u64, u64)> = mixes.iter().map(|mix| (mix.base_ms, mix.end_ms)).collect();
    assert_eq!(placed, vec![(0, 4000), (4020, 7000)]);
}

#[test]
fn the_plan_refuses_nothing_to_show_and_too_long() {
    let period = |duration_ms| Period {
        duration_ms,
        layout: Layout::Grid,
        segments: vec![],
    };
    assert!(matches!(plan(&request(vec![period(0)])), Err(JobError::BadInput(_))));
    assert!(matches!(
        plan(&request(vec![period(MAX_TOTAL_MS + 1)])),
        Err(JobError::Unsupported(_))
    ));
    // the request's sound from the start when no period has a mix
    let mut whole = request(vec![period(1000)]);
    whole.audio = Some("/w/mixed.ogg".to_string());
    let planned = plan(&whole).unwrap();
    assert_eq!(mix_sources(&whole, &planned)[0].base_ms, 0);
}

#[test]
fn frame_times_saturate() {
    assert_eq!(frame_ms(30, 30), 1000);
    assert_eq!(frame_ms(1, 30), 33);
    assert_eq!(frame_ms(u64::MAX, 30), u64::MAX / 30);
}
