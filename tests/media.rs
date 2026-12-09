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

//! `mr-gpl-helper media` on the tiny files of tests/fixtures/media: the helper's loop run in this process over pipes
//! (and as the built binary for its exit codes), its lines read back through mr-moqui's protocol decoder. Each job is
//! on a file of a second or less, so each test takes well under a second; the cancel and busy tests hold their job
//! until cancelled (`Options::hold_jobs`, feature `fake`).
//!
//! The hostile inputs (a playlist inside an AVI) are made by each test, pointing at a FIFO in its own directory: had
//! the helper opened the FIFO to read it, the open would block (no writer) and the job would never answer, and a
//! writer's non-blocking open would find a reader.

#![cfg(feature = "ffmpeg")]

use std::fs;
use std::io::{BufRead, BufReader, PipeWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use moqui_media::proto::{
    self, AdminPreset, ClientHello, Command, ErrorCode, FrameAt, FromHelper, ImageFormat, JobDirs, Pcm, Preset, Probe,
    Thumbnail, Transcode, TranscodeParams, Waveform, WebFormat,
};
use mr_gpl_helper::media::{run, Exit, Options};

const WAIT: Duration = Duration::from_secs(20);

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/media")
        .join(name)
}

/// A test's directories: `input` (the fixtures copied in), `work`, and `outside` (neither), removed when dropped.
struct Dirs {
    root: PathBuf,
    input: PathBuf,
    work: PathBuf,
    outside: PathBuf,
}

impl Dirs {
    fn new() -> Dirs {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "mr-gpl-helper-media-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let dirs = Dirs {
            input: root.join("input"),
            work: root.join("work"),
            outside: root.join("outside"),
            root,
        };
        for dir in [&dirs.input, &dirs.work, &dirs.outside] {
            fs::create_dir_all(dir).unwrap();
        }
        for name in [
            "clip.webm",
            "clip.mp4",
            "rotated.mp4",
            "tone.wav",
            "tone.mp3",
            "truncated.mp4",
            "offset.webm",
            "late.webm",
        ] {
            fs::copy(fixture(name), dirs.input.join(name)).unwrap();
        }
        dirs
    }

    fn job(&self) -> JobDirs {
        JobDirs {
            inputs: vec![s(&self.input)],
            work: s(&self.work),
            max_input_bytes: None,
        }
    }

    fn input(&self, name: &str) -> String {
        s(&self.input.join(name))
    }

    fn output(&self, name: &str) -> String {
        s(&self.work.join(name))
    }

    /// The files in the work directory, temporary ones among them.
    fn work_files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.work)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The helper running in a thread, mr-moqui's side of its pipes.
struct Helper {
    stdin: Option<PipeWriter>,
    lines: Receiver<String>,
    run: Option<JoinHandle<Exit>>,
    next_job: u64,
}

fn options() -> Options {
    Options {
        apply_limits: false,
        progress_interval: Duration::from_millis(20),
        cancel_grace: Duration::from_secs(5),
        ..Options::default()
    }
}

impl Helper {
    fn start() -> Helper {
        Helper::start_with(options())
    }

    fn start_with(options: Options) -> Helper {
        let (stdin_reader, stdin) = std::io::pipe().unwrap();
        let (stdout_reader, stdout) = std::io::pipe().unwrap();
        let run = thread::spawn(move || run(options, Box::new(stdin_reader), Box::new(stdout)));
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout_reader).lines() {
                let Ok(line) = line else {
                    return;
                };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Helper {
            stdin: Some(stdin),
            lines,
            run: Some(run),
            next_job: 0,
        }
    }

    /// Started and its hello answered.
    fn ready() -> (Helper, proto::HelperHello) {
        let mut helper = Helper::start();
        let hello = helper.hello(ClientHello::new("mr-moqui", "test"));
        (helper, hello)
    }

    fn raw(&mut self, text: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, command: Command) -> u64 {
        self.next_job += 1;
        let job = self.next_job;
        let line = proto::Request::new(job, command).encode().unwrap();
        self.raw(&line);
        job
    }

    fn hello(&mut self, hello: ClientHello) -> proto::HelperHello {
        let job = self.send(Command::Hello(hello));
        match self.answer(job) {
            FromHelper::Hello(hello) => hello,
            other => panic!("{other:?}"),
        }
    }

    fn next_line(&mut self) -> FromHelper {
        let line = self.lines.recv_timeout(WAIT).expect("a line from the helper");
        FromHelper::decode(&line).unwrap_or_else(|err| panic!("{err}: {line}"))
    }

    /// The final line of a job, passing over its progress.
    fn answer(&mut self, job: u64) -> FromHelper {
        loop {
            let line = self.next_line();
            match &line {
                FromHelper::Progress(progress) => assert_eq!(progress.job, job),
                _ if line.job() == Some(job) => return line,
                other => panic!("a line of another job: {other:?}"),
            }
        }
    }

    fn error_code(&mut self, job: u64) -> ErrorCode {
        match self.answer(job) {
            FromHelper::Error(error) => {
                assert!(!error.message.chars().any(char::is_control));
                error.code
            }
            other => panic!("not an error: {other:?}"),
        }
    }

    fn close(&mut self) -> Exit {
        drop(self.stdin.take());
        self.join()
    }

    fn join(&mut self) -> Exit {
        let run = self.run.take().unwrap();
        let deadline = Instant::now() + WAIT;
        while !run.is_finished() {
            assert!(Instant::now() < deadline, "the helper did not end");
            thread::sleep(Duration::from_millis(5));
        }
        run.join().unwrap()
    }

    fn probe(&mut self, dirs: &Dirs, path: &str) -> FromHelper {
        let job = self.send(Command::Probe(Probe {
            dirs: dirs.job(),
            input: path.to_string(),
        }));
        self.answer(job)
    }

    fn probed(&mut self, dirs: &Dirs, path: &str) -> proto::MediaInfo {
        match self.probe(dirs, path) {
            FromHelper::Probed(probed) => probed.info,
            other => panic!("{other:?}"),
        }
    }

    fn transcode(
        &mut self,
        dirs: &Dirs,
        input: &str,
        preset: Preset,
        params: TranscodeParams,
        output: &str,
    ) -> FromHelper {
        let job = self.send(Command::Transcode(Transcode {
            dirs: dirs.job(),
            input: dirs.input(input),
            preset,
            params,
            output: dirs.output(output),
        }));
        self.answer(job)
    }

    fn encoded(
        &mut self,
        dirs: &Dirs,
        input: &str,
        preset: Preset,
        params: TranscodeParams,
        output: &str,
    ) -> proto::Encoded {
        match self.transcode(dirs, input, preset, params, output) {
            FromHelper::Encoded(encoded) => {
                assert_eq!(encoded.output, dirs.output(output));
                assert_eq!(fs::metadata(&encoded.output).unwrap().len(), encoded.bytes);
                encoded
            }
            other => panic!("{other:?}"),
        }
    }
}

fn stream(info: &proto::MediaInfo, kind: proto::StreamKind) -> &proto::StreamInfo {
    info.streams
        .iter()
        .find(|stream| stream.kind == kind)
        .expect("a stream of the kind")
}

// ---- Hello and the loop ----

#[test]
fn hello_names_the_build() {
    let (mut helper, hello) = Helper::ready();
    assert_eq!(hello.protocol, proto::PROTOCOL_VERSION);
    assert_eq!(hello.helper, "mr-gpl-helper media");
    assert!(!hello.ffmpeg.is_empty());
    for encoder in ["libvpx-vp9", "libopus", "libmp3lame", "pcm_s16le", "mjpeg"] {
        assert!(
            hello.encoders.iter().any(|known| known == encoder),
            "{encoder}: {:?}",
            hello.encoders
        );
    }
    for decoder in ["h264", "hevc", "vp8", "vp9", "aac", "opus", "mp3"] {
        assert!(
            hello.decoders.iter().any(|known| known == decoder),
            "{decoder}: {:?}",
            hello.decoders
        );
    }
    for preset in Preset::BUILT_IN {
        assert!(hello.presets.contains(&preset.name()));
    }
    assert!(hello.hwaccels.is_empty(), "no acceleration was allowed");
    assert_eq!(helper.close(), Exit::Done);
}

#[test]
fn a_version_not_spoken_ends_with_exit_2() {
    let mut helper = Helper::start();
    let job = helper.send(Command::Hello(ClientHello {
        protocol: 9,
        min_protocol: 9,
        ..ClientHello::new("mr-moqui", "test")
    }));
    assert_eq!(helper.error_code(job), ErrorCode::Version);
    assert_eq!(helper.join(), Exit::Version);
    assert_eq!(Exit::Version.code(), 2);
}

#[test]
fn the_first_command_is_hello_and_unknown_ones_are_unsupported() {
    let dirs = Dirs::new();
    let mut helper = Helper::start();
    let job = helper.send(Command::Probe(Probe {
        dirs: dirs.job(),
        input: dirs.input("clip.webm"),
    }));
    assert_eq!(helper.error_code(job), ErrorCode::BadRequest);
    helper.hello(ClientHello::new("mr-moqui", "test"));
    helper.raw(r#"{"type":"teleport","job":7}"#);
    assert_eq!(helper.error_code(7), ErrorCode::Unsupported);
    let job = helper.send(Command::Compose(proto::Compose {
        dirs: dirs.job(),
        periods: vec![proto::Period {
            duration_ms: 1000,
            layout: proto::Layout::Grid,
            segments: Vec::new(),
        }],
        audio: None,
        width: 640,
        height: 360,
        preset: Preset::WebVideo,
        params: TranscodeParams::default(),
        output: dirs.output("call.webm"),
    }));
    assert_eq!(helper.error_code(job), ErrorCode::Unsupported);
    let job = helper.send(Command::Shutdown);
    assert!(matches!(helper.answer(job), FromHelper::Accepted(_)));
    assert_eq!(helper.join(), Exit::Done);
}

// ---- probe ----

#[test]
fn probe_tells_what_a_file_is() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let info = helper.probed(&dirs, &dirs.input("clip.webm"));
    assert_eq!(info.container, "matroska,webm");
    assert!(
        info.duration_ms.is_some_and(|ms| (900..=1100).contains(&ms)),
        "{info:?}"
    );
    let video = stream(&info, proto::StreamKind::Video);
    assert_eq!(
        (video.codec.as_str(), video.width, video.height),
        ("vp8", Some(160), Some(120))
    );
    assert!(video.frame_rate.is_some());
    let audio = stream(&info, proto::StreamKind::Audio);
    assert_eq!(
        (audio.codec.as_str(), audio.sample_rate, audio.channels),
        ("opus", Some(48_000), Some(1))
    );
    assert_eq!(info.tags.get("title").map(String::as_str), Some("Test clip"));

    let info = helper.probed(&dirs, &dirs.input("rotated.mp4"));
    assert!(info.container.starts_with("mov,mp4"), "{}", info.container);
    let video = stream(&info, proto::StreamKind::Video);
    assert_eq!(video.codec, "h264");
    // Made with ffmpeg's `-display_rotation 90` (counter-clockwise): shown turned 270 degrees clockwise.
    assert_eq!(video.rotation, Some(270));
    assert_eq!(stream(&info, proto::StreamKind::Audio).codec, "aac");

    let info = helper.probed(&dirs, &dirs.input("tone.mp3"));
    assert_eq!(info.container, "mp3");
    assert_eq!(stream(&info, proto::StreamKind::Audio).codec, "mp3");
    helper.close();
}

#[test]
fn a_truncated_or_missing_file_is_bad_input() {
    let dirs = Dirs::new();
    fs::write(dirs.input.join("text.mp4"), "not media at all\n").unwrap();
    let (mut helper, _) = Helper::ready();
    for name in ["truncated.mp4", "text.mp4", "missing.mp4"] {
        match helper.probe(&dirs, &dirs.input(name)) {
            FromHelper::Error(error) => assert_eq!(error.code, ErrorCode::BadInput, "{name}"),
            other => panic!("{name}: {other:?}"),
        }
    }
    helper.close();
}

// ---- Paths ----

#[test]
fn paths_outside_the_jobs_directories_are_refused() {
    let dirs = Dirs::new();
    fs::copy(fixture("clip.webm"), dirs.outside.join("secret.webm")).unwrap();
    let (mut helper, _) = Helper::ready();
    // By its text: refused as the line is read.
    let job = helper.send(Command::Probe(Probe {
        dirs: dirs.job(),
        input: s(&dirs.outside.join("secret.webm")),
    }));
    assert_eq!(helper.error_code(job), ErrorCode::BadRequest);
    // A link inside an input directory to a file outside: refused by the helper.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(dirs.outside.join("secret.webm"), dirs.input.join("link.webm")).unwrap();
        match helper.probe(&dirs, &dirs.input("link.webm")) {
            FromHelper::Error(error) => {
                assert_eq!(error.code, ErrorCode::Refused);
                assert!(!error.message.contains("secret"), "{}", error.message);
            }
            other => panic!("{other:?}"),
        }
        // An output whose directory links out of the work directory.
        std::os::unix::fs::symlink(&dirs.outside, dirs.work.join("out")).unwrap();
        let answer = helper.transcode(
            &dirs,
            "tone.wav",
            Preset::PhoneWav,
            TranscodeParams::default(),
            "out/phone.wav",
        );
        assert!(
            matches!(&answer, FromHelper::Error(error) if error.code == ErrorCode::Refused),
            "{answer:?}"
        );
        assert!(!dirs.outside.join("phone.wav").exists());
    }
    helper.close();
}

#[test]
fn a_nul_in_a_path_is_refused_as_the_line_is_read() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let line = format!(
        r#"{{"type":"probe","job":5,"dirs":{{"inputs":["{}"],"work":"{}"}},"input":"{}\u0000.webm"}}"#,
        dirs.input.display(),
        dirs.work.display(),
        dirs.input("clip.webm")
    );
    helper.raw(&line);
    assert_eq!(helper.error_code(5), ErrorCode::BadRequest);
    // The helper is still there.
    assert!(matches!(
        helper.probe(&dirs, &dirs.input("clip.webm")),
        FromHelper::Probed(_)
    ));
    helper.close();
}

// ---- Hostile inputs ----

/// A FIFO no one writes to: a reader's open would block.
#[cfg(unix)]
fn fifo(path: &Path) {
    let status = Process::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success());
}

/// Whether anyone has the FIFO open to read: a writer's non-blocking open succeeds only then.
#[cfg(unix)]
fn fifo_has_reader(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .is_ok()
}

/// A RIFF AVI with one subtitle stream whose GAB2 chunk carries `payload` (as avidec reads it).
fn gab2_avi(payload: &[u8]) -> Vec<u8> {
    fn chunk(id: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }
    fn list(kind: &[u8], body: &[u8]) -> Vec<u8> {
        let mut inner = kind.to_vec();
        inner.extend_from_slice(body);
        chunk(b"LIST", &inner)
    }
    let mut avih = vec![0u8; 56];
    avih[0..4].copy_from_slice(&40_000u32.to_le_bytes());
    avih[12..16].copy_from_slice(&16u32.to_le_bytes());
    avih[16..20].copy_from_slice(&1u32.to_le_bytes());
    avih[24..28].copy_from_slice(&1u32.to_le_bytes());
    avih[32..36].copy_from_slice(&320u32.to_le_bytes());
    avih[36..40].copy_from_slice(&240u32.to_le_bytes());
    let mut strh = vec![0u8; 56];
    strh[0..4].copy_from_slice(b"txts");
    strh[20..24].copy_from_slice(&1u32.to_le_bytes());
    strh[24..28].copy_from_slice(&25u32.to_le_bytes());
    strh[32..36].copy_from_slice(&1u32.to_le_bytes());
    strh[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    let strl = [chunk(b"strh", &strh), chunk(b"strf", &[])].concat();
    let hdrl = [chunk(b"avih", &avih), list(b"strl", &strl)].concat();
    let mut gab2 = b"GAB2\0".to_vec();
    gab2.extend_from_slice(&2u16.to_le_bytes());
    gab2.extend_from_slice(&4u32.to_le_bytes());
    gab2.extend_from_slice(&[0, b'x', 0, 0]);
    gab2.extend_from_slice(&4u16.to_le_bytes());
    gab2.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    gab2.extend_from_slice(payload);
    let movi = chunk(b"00tx", &gab2);
    let body = [b"AVI ".to_vec(), list(b"hdrl", &hdrl), list(b"movi", &movi)].concat();
    chunk(b"RIFF", &body)
}

#[cfg(unix)]
#[test]
fn a_playlist_inside_a_file_opens_nothing_else() {
    let dirs = Dirs::new();
    let inside = dirs.input.join("secret.fifo");
    let outside = dirs.outside.join("secret.fifo");
    fifo(&inside);
    fifo(&outside);
    let (a, b) = (inside.display().to_string(), outside.display().to_string());
    let hls =
        format!("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:10.0,\nfile://{a}\n#EXTINF:10.0,\n{b}\n#EXT-X-ENDLIST\n");
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("hls.avi", hls.clone().into_bytes()),
        ("ffconcat.avi", format!("ffconcat version 1.0\nfile {a}\nfile {b}\n").into_bytes()),
        (
            "concat.avi",
            format!(
                "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:1.0,\nconcat:file://{a}|subfile,,start,0,end,0,,:{b}\n#EXT-X-ENDLIST\n"
            )
            .into_bytes(),
        ),
        ("gab2.avi", gab2_avi(hls.as_bytes())),
    ];
    let (mut helper, _) = Helper::ready();
    for (name, bytes) in &files {
        fs::write(dirs.input.join(name), bytes).unwrap();
        // An answer comes (a read of a FIFO would have blocked the job), and it is bad input or a probe.
        match helper.probe(&dirs, &dirs.input(name)) {
            FromHelper::Error(error) => assert_eq!(error.code, ErrorCode::BadInput, "{name}"),
            FromHelper::Probed(probed) => {
                // The GAB2 AVI reads as an AVI with a subtitle stream FFmpeg has no decoder for; nothing else.
                assert_eq!(probed.info.container, "avi", "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
        let job = helper.send(Command::Transcode(Transcode {
            dirs: dirs.job(),
            input: dirs.input(name),
            preset: Preset::WebAudio,
            params: TranscodeParams::default(),
            output: dirs.output("out.mp3"),
        }));
        assert_eq!(helper.error_code(job), ErrorCode::BadInput, "{name}");
        assert!(!fifo_has_reader(&inside) && !fifo_has_reader(&outside), "{name}");
    }
    assert!(dirs.work_files().is_empty(), "{:?}", dirs.work_files());
    helper.close();
}

// ---- thumbnail and poster ----

fn jpeg_size(path: &str) -> (u32, u32) {
    let bytes = fs::read(path).unwrap();
    assert_eq!(&bytes[..2], &[0xff, 0xd8], "a JPEG");
    // The first SOF0..SOF2 marker's height and width.
    let mut at = 2;
    while at + 9 < bytes.len() {
        if bytes[at] == 0xff && (0xc0..=0xc2).contains(&bytes[at + 1]) {
            let h = u32::from(u16::from_be_bytes([bytes[at + 5], bytes[at + 6]]));
            let w = u32::from(u16::from_be_bytes([bytes[at + 7], bytes[at + 8]]));
            return (w, h);
        }
        at += 1;
    }
    panic!("no frame header");
}

#[test]
fn thumbnails_are_turned_and_fit_their_box() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let thumbnail =
        |helper: &mut Helper, input: &str, at: FrameAt, max: (u32, u32), format: ImageFormat, output: &str| {
            let job = helper.send(Command::Thumbnail(Thumbnail {
                dirs: dirs.job(),
                input: dirs.input(input),
                at,
                max_width: max.0,
                max_height: max.1,
                format,
                output: dirs.output(output),
            }));
            helper.answer(job)
        };
    match thumbnail(
        &mut helper,
        "clip.webm",
        FrameAt::BestOfMs(1000),
        (80, 80),
        ImageFormat::Jpeg,
        "a.jpg",
    ) {
        FromHelper::Thumbnailed(made) => {
            assert_eq!((made.width, made.height), (80, 60));
            assert_eq!(jpeg_size(&made.output), (80, 60));
            assert_eq!(fs::metadata(&made.output).unwrap().len(), made.bytes);
        }
        other => panic!("{other:?}"),
    }
    match thumbnail(
        &mut helper,
        "rotated.mp4",
        FrameAt::TimeMs(500),
        (320, 320),
        ImageFormat::Jpeg,
        "b.jpg",
    ) {
        FromHelper::Thumbnailed(made) => {
            // 160 x 120 shown upright, never scaled up.
            assert_eq!((made.width, made.height), (120, 160));
            assert_eq!(jpeg_size(&made.output), (120, 160));
            assert!((400..=600).contains(&made.at_ms), "{}", made.at_ms);
        }
        other => panic!("{other:?}"),
    }
    let answer = thumbnail(
        &mut helper,
        "clip.webm",
        FrameAt::TimeMs(0),
        (80, 80),
        ImageFormat::Webp,
        "c.webp",
    );
    assert!(
        matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::NotAvailable),
        "{answer:?}"
    );
    let answer = thumbnail(
        &mut helper,
        "tone.wav",
        FrameAt::TimeMs(0),
        (80, 80),
        ImageFormat::Jpeg,
        "d.jpg",
    );
    assert!(
        matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::BadInput),
        "{answer:?}"
    );
    match thumbnail(
        &mut helper,
        "rotated.mp4",
        FrameAt::TimeMs(0),
        (60, 60),
        ImageFormat::Png,
        "e.png",
    ) {
        FromHelper::Thumbnailed(made) => {
            assert_eq!((made.width, made.height), (44, 60));
            let bytes = fs::read(&made.output).unwrap();
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
            let size = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
            assert_eq!((size(16), size(20)), (44, 60), "IHDR");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(dirs.work_files(), vec!["a.jpg", "b.jpg", "e.png"]);
    helper.close();
}

#[test]
fn poster_is_a_full_size_jpeg() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let made = helper.encoded(
        &dirs,
        "rotated.mp4",
        Preset::Poster,
        TranscodeParams::default(),
        "poster.jpg",
    );
    assert_eq!((made.width, made.height), (Some(120), Some(160)));
    assert_eq!(jpeg_size(&made.output), (120, 160));
    assert_eq!(made.container, "jpeg");
    helper.close();
}

// ---- transcode ----

#[test]
fn web_video_is_vp9_and_opus_in_webm() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let made = helper.encoded(
        &dirs,
        "rotated.mp4",
        Preset::WebVideo,
        TranscodeParams::default(),
        "web.webm",
    );
    assert_eq!(made.container, "webm");
    assert_eq!(made.video_codec.as_deref(), Some("vp9"));
    assert_eq!(made.audio_codec.as_deref(), Some("opus"));
    assert_eq!((made.width, made.height), (Some(120), Some(160)), "turned upright");
    assert!(
        made.duration_ms.is_some_and(|ms| (800..=1200).contains(&ms)),
        "{made:?}"
    );
    let info = helper.probed(&dirs, &made.output);
    let video = stream(&info, proto::StreamKind::Video);
    assert_eq!(
        (video.codec.as_str(), video.width, video.height, video.rotation),
        ("vp9", Some(120), Some(160), None)
    );
    assert_eq!(stream(&info, proto::StreamKind::Audio).codec, "opus");
    // MP4 is the H.264 build's.
    let params = TranscodeParams {
        web_format: Some(WebFormat::Mp4),
        ..TranscodeParams::default()
    };
    let answer = helper.transcode(&dirs, "clip.webm", Preset::WebVideo, params, "web.mp4");
    if cfg!(feature = "h264") {
        assert!(matches!(answer, FromHelper::Encoded(_)), "{answer:?}");
    } else {
        assert!(
            matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::NotAvailable),
            "{answer:?}"
        );
    }
    helper.close();
}

#[test]
fn web_audio_is_mp3_and_honours_a_trim() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let made = helper.encoded(&dirs, "clip.mp4", Preset::WebAudio, TranscodeParams::default(), "a.mp3");
    assert_eq!(
        (
            made.container.as_str(),
            made.audio_codec.as_deref(),
            made.video_codec.as_deref()
        ),
        ("mp3", Some("mp3"), None)
    );
    let params = TranscodeParams {
        start_ms: Some(200),
        end_ms: Some(700),
        ..TranscodeParams::default()
    };
    let made = helper.encoded(&dirs, "tone.wav", Preset::WebAudio, params, "trim.mp3");
    let info = helper.probed(&dirs, &made.output);
    let ms = info.duration_ms.unwrap();
    assert!((420..=600).contains(&ms), "{ms}");
    helper.close();
}

#[test]
fn voice_ogg_is_mono_opus() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let made = helper.encoded(
        &dirs,
        "clip.webm",
        Preset::VoiceOgg,
        TranscodeParams::default(),
        "voice.ogg",
    );
    assert_eq!(
        (made.container.as_str(), made.audio_codec.as_deref()),
        ("ogg", Some("opus"))
    );
    let info = helper.probed(&dirs, &made.output);
    let audio = stream(&info, proto::StreamKind::Audio);
    assert_eq!(
        (audio.codec.as_str(), audio.channels, audio.sample_rate),
        ("opus", Some(1), Some(48_000))
    );
    assert!(info
        .streams
        .iter()
        .all(|stream| stream.kind == proto::StreamKind::Audio));
    helper.close();
}

#[test]
fn phone_wav_is_pcm_at_the_rate_asked() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let made = helper.encoded(
        &dirs,
        "tone.mp3",
        Preset::PhoneWav,
        TranscodeParams::default(),
        "8k.wav",
    );
    let info = helper.probed(&dirs, &made.output);
    let audio = stream(&info, proto::StreamKind::Audio);
    assert_eq!(
        (audio.codec.as_str(), audio.channels, audio.sample_rate),
        ("pcm_s16le", Some(1), Some(8_000))
    );
    let params = TranscodeParams {
        sample_rate: Some(16_000),
        ..TranscodeParams::default()
    };
    let made = helper.encoded(&dirs, "tone.mp3", Preset::PhoneWav, params, "16k.wav");
    let info = helper.probed(&dirs, &made.output);
    assert_eq!(stream(&info, proto::StreamKind::Audio).sample_rate, Some(16_000));
    helper.close();
}

#[test]
fn an_admins_preset_is_checked_at_the_hello_and_made() {
    let dirs = Dirs::new();
    let mut helper = Helper::start();
    let good = AdminPreset {
        name: "small".to_string(),
        container: "webm".to_string(),
        video_codec: Some("libvpx".to_string()),
        audio_codec: Some("libopus".to_string()),
        options: [("deadline:v", "realtime"), ("cpu-used:v", "8"), ("b:a", "24000")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        filter: Some("hflip,fps=10".to_string()),
    };
    let reads_files = AdminPreset {
        name: "sneaky".to_string(),
        filter: Some("movie=/etc/passwd".to_string()),
        ..good.clone()
    };
    let resizes = AdminPreset {
        name: "resizes".to_string(),
        filter: Some("scale=80:-2".to_string()),
        ..good.clone()
    };
    let no_encoder = AdminPreset {
        name: "hevc".to_string(),
        video_codec: Some("libx265".to_string()),
        filter: None,
        ..good.clone()
    };
    let hello = helper.hello(ClientHello {
        presets: vec![good, reads_files, resizes, no_encoder],
        ..ClientHello::new("mr-moqui", "test")
    });
    assert!(hello.presets.contains(&"admin:small".to_string()));
    for left_out in ["admin:sneaky", "admin:resizes", "admin:hevc"] {
        assert!(!hello.presets.iter().any(|name| name == left_out), "{left_out}");
    }
    let params = TranscodeParams {
        max_width: Some(80),
        ..TranscodeParams::default()
    };
    let made = helper.encoded(
        &dirs,
        "clip.webm",
        Preset::Admin("small".to_string()),
        params,
        "small.webm",
    );
    assert_eq!(
        (made.width, made.height, made.video_codec.as_deref()),
        (Some(80), Some(60), Some("vp8"))
    );
    let answer = helper.transcode(
        &dirs,
        "clip.webm",
        Preset::Admin("sneaky".to_string()),
        TranscodeParams::default(),
        "x.webm",
    );
    assert!(
        matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::Unsupported),
        "{answer:?}"
    );
    helper.close();
}

// ---- waveform and pcm ----

#[test]
fn waveform_has_the_peaks_asked() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    for count in [1, 50, 4000] {
        let job = helper.send(Command::Waveform(Waveform {
            dirs: dirs.job(),
            input: dirs.input("tone.mp3"),
            peaks: count,
        }));
        match helper.answer(job) {
            FromHelper::Peaks(peaks) => {
                assert_eq!(peaks.peaks.len(), count as usize);
                assert!(peaks.peaks.iter().any(|&peak| peak > 0), "not silence");
                assert!(
                    peaks.duration_ms.is_some_and(|ms| (900..=1100).contains(&ms)),
                    "{:?}",
                    peaks.duration_ms
                );
            }
            other => panic!("{other:?}"),
        }
    }
    helper.close();
}

#[test]
fn pcm_is_16khz_mono_s16le() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let job = helper.send(Command::Pcm(Pcm {
        dirs: dirs.job(),
        input: dirs.input("clip.mp4"),
        output: dirs.output("speech.pcm"),
    }));
    match helper.answer(job) {
        FromHelper::Encoded(made) => {
            assert_eq!(
                (made.container.as_str(), made.audio_codec.as_deref()),
                ("s16le", Some("pcm_s16le"))
            );
            let bytes = fs::read(&made.output).unwrap();
            assert_eq!(bytes.len() as u64, made.bytes);
            assert_eq!(bytes.len() % 2, 0);
            // About one second at 16 kHz, two bytes a sample, no header.
            assert!((28_000..=36_000).contains(&bytes.len()), "{}", bytes.len());
            assert!(made.duration_ms.is_some_and(|ms| (900..=1100).contains(&ms)));
        }
        other => panic!("{other:?}"),
    }
    helper.close();
}

// ---- One job at a time, cancel ----

/// A helper whose transcodes wait after their first packet until cancelled (feature `fake`), so a second job and a
/// cancel surely meet a running one.
fn held() -> Helper {
    let mut helper = Helper::start_with(Options {
        hold_jobs: true,
        ..options()
    });
    helper.hello(ClientHello::new("mr-moqui", "test"));
    helper
}

fn web_video(dirs: &Dirs, input: &str, output: &str) -> Command {
    Command::Transcode(Transcode {
        dirs: dirs.job(),
        input: dirs.input(input),
        preset: Preset::WebVideo,
        params: TranscodeParams::default(),
        output: dirs.output(output),
    })
}

#[test]
fn a_second_job_is_busy_and_cancel_removes_the_partial_output() {
    let dirs = Dirs::new();
    let mut helper = held();
    let first = helper.send(web_video(&dirs, "clip.webm", "first.webm"));
    let second = helper.send(Command::Probe(Probe {
        dirs: dirs.job(),
        input: dirs.input("clip.webm"),
    }));
    loop {
        match helper.next_line() {
            FromHelper::Progress(progress) => assert_eq!(progress.job, first),
            FromHelper::Error(error) if error.job == Some(second) => {
                assert_eq!(error.code, ErrorCode::Busy);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    // Held after its first packet: its temporary output is there.
    let deadline = Instant::now() + WAIT;
    while dirs.work_files().is_empty() {
        assert!(Instant::now() < deadline, "no temporary output");
        thread::sleep(Duration::from_millis(5));
    }
    helper.raw(&proto::Request::new(first, Command::Cancel).encode().unwrap());
    assert_eq!(helper.error_code(first), ErrorCode::Cancelled);
    assert!(dirs.work_files().is_empty(), "{:?}", dirs.work_files());
    // The next job runs (and is held: cancel it too).
    let third = helper.send(web_video(&dirs, "clip.webm", "third.webm"));
    match helper.next_line() {
        FromHelper::Progress(progress) => assert_eq!(progress.job, third),
        other => panic!("{other:?}"),
    }
    helper.raw(&proto::Request::new(third, Command::Cancel).encode().unwrap());
    assert_eq!(helper.error_code(third), ErrorCode::Cancelled);
    helper.close();
}

#[test]
fn shutdown_cancels_a_running_job_first() {
    let dirs = Dirs::new();
    let mut helper = held();
    let job = helper.send(web_video(&dirs, "clip.webm", "out.webm"));
    match helper.next_line() {
        FromHelper::Progress(progress) => assert_eq!(progress.job, job),
        other => panic!("{other:?}"),
    }
    let shutdown = helper.send(Command::Shutdown);
    assert_eq!(helper.error_code(job), ErrorCode::Cancelled);
    assert!(matches!(helper.answer(shutdown), FromHelper::Accepted(_)));
    assert_eq!(helper.join(), Exit::Done);
    assert!(dirs.work_files().is_empty(), "{:?}", dirs.work_files());
}

// ---- Files the review found faults with ----

/// An EBML element: its id, a size of 8 bytes, its body.
fn el(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = id.to_vec();
    out.push(0x01);
    out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    out.extend_from_slice(body);
    out
}

fn uint(id: &[u8], value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = bytes.iter().take_while(|&&b| b == 0).count().min(7);
    el(id, &bytes[skip..])
}

/// A Matroska file of one track (`track`, the body of its TrackEntry after the codec) and simple blocks at the
/// cluster times given, in a timescale of `timescale` ns.
fn matroska(timescale: u64, codec: &[u8], track: &[u8], blocks: &[(u64, Vec<u8>)]) -> Vec<u8> {
    let ebml = el(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &[
            uint(&[0x42, 0x86], 1),
            uint(&[0x42, 0xf7], 1),
            uint(&[0x42, 0xf2], 4),
            uint(&[0x42, 0xf3], 8),
            el(&[0x42, 0x82], b"matroska"),
            uint(&[0x42, 0x87], 4),
            uint(&[0x42, 0x85], 2),
        ]
        .concat(),
    );
    let info = el(
        &[0x15, 0x49, 0xa9, 0x66],
        &[
            uint(&[0x2a, 0xd7, 0xb1], timescale),
            el(&[0x4d, 0x80], b"x"),
            el(&[0x57, 0x41], b"x"),
        ]
        .concat(),
    );
    let kind = if codec.starts_with(b"V_") { 1 } else { 2 };
    let entry = [
        uint(&[0xd7], 1),
        uint(&[0x73, 0xc5], 1),
        uint(&[0x83], kind),
        el(&[0x86], codec),
        track.to_vec(),
    ]
    .concat();
    let tracks = el(&[0x16, 0x54, 0xae, 0x6b], &el(&[0xae], &entry));
    let mut clusters = Vec::new();
    for (time, data) in blocks {
        let block = [vec![0x81, 0, 0, 0x80], data.clone()].concat();
        clusters.extend(el(
            &[0x1f, 0x43, 0xb6, 0x75],
            &[uint(&[0xe7], *time), el(&[0xa3], &block)].concat(),
        ));
    }
    [ebml, el(&[0x18, 0x53, 0x80, 0x67], &[info, tracks, clusters].concat())].concat()
}

#[test]
fn audio_with_no_sample_format_is_bad_input_not_a_crash() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    // 44.1 kHz stereo, no CodecPrivate: FLAC and ALAC then have no sample format (FFmpeg names it with a null pointer).
    let audio = el(
        &[0xe1],
        &[el(&[0xb5], &44_100f64.to_be_bytes()), uint(&[0x9f], 2)].concat(),
    );
    let blocks: Vec<(u64, Vec<u8>)> = (0..5).map(|i| (i * 20, vec![0x5a; 40])).collect();
    for codec in [
        "A_FLAC",
        "A_ALAC",
        "A_OPUS",
        "A_VORBIS",
        "A_AAC",
        "A_MPEG/L3",
        "A_AC3",
        "A_EAC3",
    ] {
        let name = format!("{}.mkv", codec.replace('/', "_"));
        fs::write(
            dirs.input.join(&name),
            matroska(1_000_000, codec.as_bytes(), &audio, &blocks),
        )
        .unwrap();
        let job = helper.send(Command::Waveform(Waveform {
            dirs: dirs.job(),
            input: dirs.input(&name),
            peaks: 10,
        }));
        match helper.answer(job) {
            FromHelper::Error(error) => {
                assert!(
                    matches!(error.code, ErrorCode::BadInput | ErrorCode::Unsupported),
                    "{codec}: {error:?}"
                )
            }
            FromHelper::Peaks(_) => {}
            other => panic!("{codec}: {other:?}"),
        }
        for (preset, output) in [(Preset::WebAudio, "x.mp3"), (Preset::PhoneWav, "x.wav")] {
            match helper.transcode(&dirs, &name, preset, TranscodeParams::default(), output) {
                FromHelper::Error(error) => assert_ne!(error.code, ErrorCode::Internal, "{codec}: {error:?}"),
                FromHelper::Encoded(_) => {}
                other => panic!("{codec}: {other:?}"),
            }
        }
    }
    helper.close();
}

#[test]
fn a_frame_far_in_the_future_ends_a_best_of_thumbnail() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let job = helper.send(Command::Thumbnail(Thumbnail {
        dirs: dirs.job(),
        input: dirs.input("clip.webm"),
        at: FrameAt::TimeMs(0),
        max_width: 64,
        max_height: 64,
        format: ImageFormat::Jpeg,
        output: dirs.output("t.jpg"),
    }));
    assert!(matches!(helper.answer(job), FromHelper::Thumbnailed(_)));
    let jpeg = fs::read(dirs.work.join("t.jpg")).unwrap();
    let video = el(&[0xe0], &[uint(&[0xb0], 64), uint(&[0xba], 48)].concat());
    let cases = [
        // A time base of a second: the second frame is past what milliseconds hold.
        (
            "huge.mkv",
            matroska(
                1_000_000_000,
                b"V_MJPEG",
                &video,
                &[(0, vec![0; 64]), (1 << 60, jpeg.clone())],
            ),
        ),
        // A millisecond: 2^50 ms on.
        (
            "far.mkv",
            matroska(
                1_000_000,
                b"V_MJPEG",
                &video,
                &[(0, vec![0; 64]), (1 << 50, jpeg.clone())],
            ),
        ),
    ];
    for (name, bytes) in cases {
        fs::write(dirs.input.join(name), bytes).unwrap();
        let started = Instant::now();
        let job = helper.send(Command::Thumbnail(Thumbnail {
            dirs: dirs.job(),
            input: dirs.input(name),
            at: FrameAt::BestOfMs(10_000),
            max_width: 64,
            max_height: 64,
            format: ImageFormat::Jpeg,
            output: dirs.output(&format!("{name}.jpg")),
        }));
        let answer = helper.answer(job);
        assert!(started.elapsed() < Duration::from_secs(5), "{name}");
        assert!(
            matches!(&answer, FromHelper::Thumbnailed(_))
                || matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::BadInput),
            "{name}: {answer:?}"
        );
    }
    helper.close();
}

#[test]
fn sound_and_picture_keep_their_offset() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    // The sound starts half a second after the picture: the output is 1.5 s, not both shifted to 0 (1 s).
    let made = helper.encoded(
        &dirs,
        "offset.webm",
        Preset::WebVideo,
        TranscodeParams::default(),
        "o.webm",
    );
    let info = helper.probed(&dirs, &made.output);
    let ms = info.duration_ms.unwrap();
    assert!((1400..=1650).contains(&ms), "{ms}");
    // A file whose time starts at 10 s: the output starts at 0, and progress counts from the start.
    let job = helper.send(web_video(&dirs, "late.webm", "l.webm"));
    loop {
        match helper.next_line() {
            FromHelper::Progress(progress) => assert!(progress.processed_ms < 2000, "{progress:?}"),
            FromHelper::Encoded(made) if made.job == job => {
                let info = helper.probed(&dirs, &made.output);
                assert!(info.duration_ms.is_some_and(|ms| ms < 1500), "{info:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    helper.close();
}

#[test]
fn a_trim_past_the_end_is_held_to_the_input() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    for end in [u64::MAX, u64::MAX - 615, 5_000] {
        let params = TranscodeParams {
            end_ms: Some(end),
            ..TranscodeParams::default()
        };
        let made = helper.encoded(&dirs, "tone.wav", Preset::WebAudio, params, "e.mp3");
        assert!(
            made.duration_ms.is_some_and(|ms| (900..=1200).contains(&ms)),
            "{end}: {made:?}"
        );
    }
    let params = TranscodeParams {
        start_ms: Some(5_000),
        ..TranscodeParams::default()
    };
    let answer = helper.transcode(&dirs, "tone.wav", Preset::WebAudio, params, "s.mp3");
    assert!(
        matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::BadInput),
        "{answer:?}"
    );
    helper.close();
}

/// clip.mp4 with each track's data reference made an external alias to `relative` (FFmpeg resolves it beside the
/// input's URL, which for the helper's own I/O is none: the working directory).
fn with_dref(mp4: &[u8], relative: &str) -> Vec<u8> {
    fn alis(relative: &str) -> Vec<u8> {
        let levels = relative.matches('/').count() as u16 + 1;
        let mut body = vec![0u8; 10 + 1 + 27 + 12 + 1 + 63 + 16];
        body.extend_from_slice(&1u16.to_be_bytes());
        body.extend_from_slice(&levels.to_be_bytes());
        body.extend_from_slice(&[0; 16]);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&(relative.len() as u16).to_be_bytes());
        body.extend_from_slice(relative.as_bytes());
        if relative.len() % 2 == 1 {
            body.push(0);
        }
        body.extend_from_slice(&[0xff, 0xff, 0, 0]);
        let entry = [b"alis".to_vec(), vec![0; 4], body].concat();
        [((entry.len() + 4) as u32).to_be_bytes().to_vec(), entry].concat()
    }
    fn walk(buf: &[u8], relative: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 8 <= buf.len() {
            let size = u32::from_be_bytes(buf[at..at + 4].try_into().unwrap()) as usize;
            let kind = &buf[at + 4..at + 8];
            let mut body = buf[at + 8..at + size].to_vec();
            if kind == b"dref" {
                body = [vec![0; 4], 1u32.to_be_bytes().to_vec(), alis(relative)].concat();
            } else if [&b"moov"[..], b"trak", b"mdia", b"minf", b"dinf"].contains(&kind) {
                body = walk(&body, relative);
            }
            out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(&body);
            at += size;
        }
        out
    }
    walk(mp4, relative)
}

#[cfg(unix)]
#[test]
fn a_mov_data_reference_opens_nothing() {
    let dirs = Dirs::new();
    // FFmpeg would open the alias relative to the input's URL: none here (the working directory, the crate's root
    // under cargo test), or beside the file. A FIFO at both; FFmpeg with drefs on blocks opening either.
    let relative = format!("target/media-dref-{}/secret.fifo", std::process::id());
    let near_cwd = Path::new(env!("CARGO_MANIFEST_DIR")).join(&relative);
    let near_input = dirs.input.join(&relative);
    for fifo_path in [&near_cwd, &near_input] {
        fs::create_dir_all(fifo_path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(fifo_path);
        fifo(fifo_path);
    }
    fs::write(
        dirs.input.join("dref.mov"),
        with_dref(&fs::read(fixture("clip.mp4")).unwrap(), &relative),
    )
    .unwrap();
    let (mut helper, _) = Helper::ready();
    let answer = helper.probe(&dirs, &dirs.input("dref.mov"));
    assert!(
        matches!(&answer, FromHelper::Probed(_))
            || matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::BadInput),
        "{answer:?}"
    );
    let answer = helper.transcode(
        &dirs,
        "dref.mov",
        Preset::WebVideo,
        TranscodeParams::default(),
        "d.webm",
    );
    assert!(
        matches!(&answer, FromHelper::Error(e) if e.code == ErrorCode::BadInput),
        "{answer:?}"
    );
    assert!(!fifo_has_reader(&near_cwd) && !fifo_has_reader(&near_input));
    let _ = fs::remove_dir_all(near_cwd.parent().unwrap());
    helper.close();
}

// ---- The program ----

#[test]
fn the_program_answers_and_exits_by_its_codes() {
    let dirs = Dirs::new();
    let exe = env!("CARGO_BIN_EXE_mr-gpl-helper");
    let mut child = Process::new(exe)
        .args(["media", "--root", &s(&dirs.root)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut read = || {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        FromHelper::decode(&line).unwrap_or_else(|err| panic!("{err}: {line}"))
    };
    let hello = proto::Request::new(1, Command::Hello(ClientHello::new("mr-moqui", "test")))
        .encode()
        .unwrap();
    writeln!(stdin, "{hello}").unwrap();
    assert!(matches!(read(), FromHelper::Hello(_)));
    let probe = proto::Request::new(
        2,
        Command::Probe(Probe {
            dirs: dirs.job(),
            input: dirs.input("clip.webm"),
        }),
    )
    .encode()
    .unwrap();
    writeln!(stdin, "{probe}").unwrap();
    let answer = loop {
        match read() {
            FromHelper::Progress(_) => {}
            other => break other,
        }
    };
    assert!(matches!(answer, FromHelper::Probed(_)), "{answer:?}");
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
    let mut log = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut log).unwrap();
    assert!(!log.contains("clip.webm"), "the log holds no path: {log}");

    // A version it does not speak: exit 2.
    let mut child = Process::new(exe)
        .arg("media")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let hello = proto::Request::new(
        1,
        Command::Hello(ClientHello {
            protocol: 99,
            min_protocol: 99,
            ..ClientHello::new("mr-moqui", "test")
        }),
    )
    .encode()
    .unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "{hello}").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(2));

    // A root that is not a directory: exit 1.
    let output = Process::new(exe)
        .args(["media", "--root", &s(&dirs.root.join("nowhere"))])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn a_job_outside_the_roots_is_refused() {
    let dirs = Dirs::new();
    let mut helper = Helper::start_with(Options {
        roots: vec![fs::canonicalize(&dirs.work).unwrap()],
        ..options()
    });
    helper.hello(ClientHello::new("mr-moqui", "test"));
    match helper.probe(&dirs, &dirs.input("clip.webm")) {
        FromHelper::Error(error) => assert_eq!(error.code, ErrorCode::Refused),
        other => panic!("{other:?}"),
    }
    helper.close();
}

/// The operator's build: MP4 with H.264 and AAC, and a hardware H.264 encoder where the hello allows one and it
/// works (VideoToolbox on a Mac; none is tried when not allowed).
#[cfg(feature = "h264")]
#[test]
fn the_h264_build_makes_mp4() {
    let dirs = Dirs::new();
    let (mut helper, hello) = Helper::ready();
    assert!(hello.encoders.iter().any(|known| known == "libx264"));
    assert!(hello.encoders.iter().any(|known| known == "aac"));
    let mp4 = TranscodeParams {
        web_format: Some(WebFormat::Mp4),
        ..TranscodeParams::default()
    };
    let made = helper.encoded(&dirs, "clip.webm", Preset::WebVideo, mp4.clone(), "web.mp4");
    assert_eq!(
        (
            made.container.as_str(),
            made.video_codec.as_deref(),
            made.audio_codec.as_deref()
        ),
        ("mp4", Some("h264"), Some("aac"))
    );
    let made = helper.encoded(&dirs, "tone.wav", Preset::WebAudio, mp4.clone(), "web.m4a");
    assert_eq!(made.audio_codec.as_deref(), Some("aac"));
    helper.close();

    let mut helper = Helper::start();
    let hello = helper.hello(ClientHello {
        hwaccel: vec!["videotoolbox".to_string(), "cuda".to_string()],
        ..ClientHello::new("mr-moqui", "test")
    });
    if !hello.hwaccels.is_empty() {
        let made = helper.encoded(&dirs, "clip.webm", Preset::WebVideo, mp4, "hw.mp4");
        assert_eq!(made.video_codec.as_deref(), Some("h264"));
    }
    helper.close();
}

#[test]
fn an_admins_preset_that_could_reach_a_file_is_left_out() {
    let base = AdminPreset {
        name: "ok".to_string(),
        container: "webm".to_string(),
        video_codec: Some("libvpx".to_string()),
        audio_codec: None,
        options: Default::default(),
        filter: None,
    };
    let with = |name: &str, change: &dyn Fn(&mut AdminPreset)| {
        let mut preset = AdminPreset {
            name: name.to_string(),
            ..base.clone()
        };
        change(&mut preset);
        preset
    };
    let option = |key: &str, value: &str| {
        let (key, value) = (key.to_string(), value.to_string());
        move |preset: &mut AdminPreset| {
            preset.options.insert(key.clone(), value.clone());
        }
    };
    let presets = vec![
        base.clone(),
        with("image", &|p| p.container = "image2".to_string()),
        with("segment", &|p| p.container = "segment".to_string()),
        with("passlog", &option("passlogfile:v", "/tmp/x")),
        with("stats", &option("stats:v", "/tmp/x")),
        with("params", &option("x264-params", "stats=/tmp/x")),
        with("opts", &option("x264opts", "x")),
        with("whitelist", &option("protocol_whitelist", "file")),
        with("quoted", &|p| {
            p.filter = Some("null@x'=movie=/etc/passwd',hflip".to_string())
        }),
    ];
    let mut helper = Helper::start();
    let hello = helper.hello(ClientHello {
        presets,
        ..ClientHello::new("mr-moqui", "test")
    });
    let admin: Vec<&String> = hello.presets.iter().filter(|name| name.starts_with("admin:")).collect();
    assert_eq!(admin, vec!["admin:ok"]);
    helper.close();
}

/// SVT-AV1 says nothing on standard error but its errors: its banner would flood the helper's log.
#[test]
fn svt_av1_is_quiet() {
    let dirs = Dirs::new();
    let mut child = Process::new(env!("CARGO_BIN_EXE_mr-gpl-helper"))
        .arg("media")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let av1 = AdminPreset {
        name: "av1".to_string(),
        container: "webm".to_string(),
        video_codec: Some("libsvtav1".to_string()),
        audio_codec: None,
        options: [("preset:v".to_string(), "12".to_string())].into_iter().collect(),
        filter: None,
    };
    let lines = [
        proto::Request::new(
            1,
            Command::Hello(ClientHello {
                presets: vec![av1],
                ..ClientHello::new("mr-moqui", "test")
            }),
        ),
        proto::Request::new(
            2,
            Command::Transcode(Transcode {
                dirs: dirs.job(),
                input: dirs.input("clip.webm"),
                preset: Preset::Admin("av1".to_string()),
                params: TranscodeParams::default(),
                output: dirs.output("a.webm"),
            }),
        ),
    ];
    for line in &lines {
        writeln!(stdin, "{}", line.encode().unwrap()).unwrap();
    }
    let answer = loop {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        match FromHelper::decode(&line).unwrap() {
            FromHelper::Hello(_) | FromHelper::Progress(_) => {}
            other => break other,
        }
    };
    assert!(matches!(answer, FromHelper::Encoded(_)), "{answer:?}");
    drop(stdin);
    assert_eq!(child.wait().unwrap().code(), Some(0));
    let mut log = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut log).unwrap();
    assert!(!log.contains("Svt["), "{log}");
}

#[test]
fn an_input_over_the_jobs_limit_is_bad_input() {
    let dirs = Dirs::new();
    let (mut helper, _) = Helper::ready();
    let size = fs::metadata(dirs.input.join("clip.webm")).unwrap().len();
    for (most, ok) in [(size, true), (size - 1, false)] {
        let job = helper.send(Command::Probe(Probe {
            dirs: JobDirs {
                max_input_bytes: Some(most),
                ..dirs.job()
            },
            input: dirs.input("clip.webm"),
        }));
        match helper.answer(job) {
            FromHelper::Probed(_) => assert!(ok),
            FromHelper::Error(error) => assert!(!ok && error.code == ErrorCode::BadInput, "{error:?}"),
            other => panic!("{other:?}"),
        }
    }
    helper.close();
}

#[test]
fn threads_from_the_hello_are_taken() {
    let dirs = Dirs::new();
    let mut helper = Helper::start();
    helper.hello(ClientHello {
        threads: Some(1),
        ..ClientHello::new("mr-moqui", "test")
    });
    let made = helper.encoded(
        &dirs,
        "clip.webm",
        Preset::WebVideo,
        TranscodeParams::default(),
        "t.webm",
    );
    assert_eq!(made.video_codec.as_deref(), Some("vp9"));
    helper.close();
}
