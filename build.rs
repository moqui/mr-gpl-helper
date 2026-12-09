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

//! With the media subcommand: the release of the FFmpeg linked (`FFMPEG_VERSION` of its `libavutil/ffversion.h`,
//! found through pkg-config as ffmpeg-sys-next finds the libraries) as `MR_FFMPEG_VERSION`, for the hello. Without
//! it, or when the header is not found, nothing: the helper then reports libavcodec's version.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    if std::env::var_os("CARGO_FEATURE_FFMPEG").is_none() {
        return;
    }
    let Ok(output) = Command::new("pkg-config")
        .args(["--variable=includedir", "libavutil"])
        .output()
    else {
        return;
    };
    let include = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if include.is_empty() {
        return;
    }
    let header = std::path::Path::new(&include).join("libavutil").join("ffversion.h");
    println!("cargo:rerun-if-changed={}", header.display());
    let Ok(text) = std::fs::read_to_string(&header) else {
        return;
    };
    let version = text.lines().find_map(|line| {
        let rest = line.strip_prefix("#define FFMPEG_VERSION")?.trim();
        let version = rest.trim_matches('"');
        let ok = !version.is_empty()
            && version.len() <= 40
            && version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_+~".contains(c));
        ok.then(|| version.to_string())
    });
    if let Some(version) = version {
        println!("cargo:rustc-env=MR_FFMPEG_VERSION={version}");
    }
}
