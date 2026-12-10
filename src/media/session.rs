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

//! The helper's loop. A thread reads mr-moqui's lines from standard input (bounded, moqui-helper's framing) into a
//! channel; this loop answers the hello, starts each job on a thread of its own, and reads on while it runs, so a
//! `cancel` reaches a running job and a second job is answered `busy`.
//!
//! - **The hello first.** Anything before it is refused; a hello whose versions do not meet ours is answered with an
//!   `error` of code `version` and the helper ends (exit 2). The hello sets the memory limit, finds the build's
//!   decoders and encoders, tries the hardware encoders it allows (a build with `h264` only), and checks the admin's
//!   presets.
//! - **One job at a time.** Whether a job runs is one flag under a lock; the job's thread writes its final line and
//!   clears the flag under that lock, so the next request, which mr-moqui sends after reading that line, is never
//!   answered `busy`.
//! - **Ending.** `shutdown` or the end of input cancels a running job and waits a little for it to remove its
//!   temporary output, then ends (exit 0); `accepted` answers `shutdown` after the job's own last line. Standard
//!   output closed ends the helper (exit 3).

use std::io::{BufReader, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use moqui_media::proto::{
    self, Accepted, ClientHello, Command, ErrorCode, FromHelper, HelperHello, ReadLine, Request, MAX_NAME,
};

use super::av::{self, Capabilities};
use super::files::JobFiles;
use super::job::{clean, Job, JobError, JobResult};
use super::presets::{self, Context};
use super::{audio, compose, picture, probe, sandbox, transcode, Exit, Options};
use crate::log::cut;
use crate::{debug, error, info, warn};

const HELPER_NAME: &str = "moqui-gpl-helper media";
/// The lines waiting for the loop; a full channel blocks the reader, never grows a queue.
const CHANNEL_DEPTH: usize = 64;

/// Control leaves the loop with the reason it ended.
type Flow = Result<(), Exit>;

/// Standard output, shared by the loop and the job's thread: one line at a time, and closed once a write fails.
#[derive(Clone)]
pub(super) struct Out(Arc<Mutex<Writer>>);

struct Writer {
    writer: Box<dyn Write + Send>,
    closed: bool,
}

impl Out {
    fn new(writer: Box<dyn Write + Send>) -> Out {
        Out(Arc::new(Mutex::new(Writer { writer, closed: false })))
    }

    /// Writes a line; `false` once standard output is closed.
    pub(super) fn write(&self, line: &FromHelper) -> bool {
        let mut writer = lock(&self.0);
        if writer.closed {
            return false;
        }
        match line.encode() {
            Ok(text) => {
                if proto::write_line(&mut writer.writer, &text).is_err() {
                    writer.closed = true;
                    return false;
                }
                true
            }
            Err(err) => {
                error!("a {} line was not written: {err}", line.type_name());
                true
            }
        }
    }
}

/// A lock even after a thread holding it panicked (the job's thread catches its panics; this is for the rest).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

enum Event {
    Input(ReadLine),
    InputClosed,
    JobEnded { job: u64, output_closed: bool },
}

/// The job running, as the loop knows it.
struct Running {
    job: u64,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

pub(super) struct Session {
    options: Options,
    out: Out,
    tx: SyncSender<Event>,
    rx: Receiver<Event>,
    /// The id of the job running, cleared by its thread under this lock with its last line written.
    busy: Arc<Mutex<Option<u64>>>,
    running: Option<Running>,
    context: Option<Arc<Context>>,
}

impl Session {
    pub(super) fn new(options: Options, output: Box<dyn Write + Send>) -> Session {
        let (tx, rx) = mpsc::sync_channel(CHANNEL_DEPTH);
        Session {
            options,
            out: Out::new(output),
            tx,
            rx,
            busy: Arc::new(Mutex::new(None)),
            running: None,
            context: None,
        }
    }

    pub(super) fn run(mut self, input: Box<dyn Read + Send>) -> Exit {
        spawn_input(input, self.tx.clone());
        info!("starting");
        let exit = loop {
            // The session holds a sender, so the channel never closes while it runs.
            let Ok(event) = self.rx.recv() else {
                break Exit::Done;
            };
            if let Err(exit) = self.handle(event) {
                break exit;
            }
        };
        info!("ending ({exit:?})");
        exit
    }

    fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::Input(line) => self.line(line),
            Event::InputClosed => {
                info!("standard input closed");
                self.stop_job();
                Err(Exit::Done)
            }
            Event::JobEnded { job, output_closed } => {
                if self.running.as_ref().is_some_and(|running| running.job == job) {
                    if let Some(running) = self.running.take() {
                        let _ = running.handle.join();
                    }
                }
                if output_closed {
                    Err(Exit::OutputClosed)
                } else {
                    Ok(())
                }
            }
        }
    }

    fn write(&self, line: &FromHelper) -> Flow {
        if self.out.write(line) {
            Ok(())
        } else {
            Err(Exit::OutputClosed)
        }
    }

    fn error(&self, job: u64, code: ErrorCode, message: &str) -> Flow {
        self.write(&FromHelper::error(Some(job), code, message))
    }

    fn line(&mut self, line: ReadLine) -> Flow {
        match line {
            ReadLine::Line(text) => match Request::decode(&text) {
                Ok(request) => self.request(request),
                Err(err) => match err.request_id() {
                    Some(job) => {
                        warn!("job {job}: a line was refused: {err}");
                        self.error(job, ErrorCode::BadRequest, &cut(&err.to_string(), 200))
                    }
                    None => {
                        warn!("a line from mr-moqui could not be read: {}", cut(&err.to_string(), 200));
                        Ok(())
                    }
                },
            },
            ReadLine::TooLong(len) => {
                warn!("a line of {len} bytes from mr-moqui was over the limit and dropped");
                Ok(())
            }
            ReadLine::NotUtf8 => {
                warn!("a line from mr-moqui was not UTF-8 and dropped");
                Ok(())
            }
            ReadLine::Eof => Err(Exit::Done),
        }
    }

    fn request(&mut self, Request { job, command }: Request) -> Flow {
        let Some(context) = self.context.clone() else {
            return match command {
                Command::Hello(hello) => self.hello(job, &hello),
                _ => self.error(job, ErrorCode::BadRequest, "the first command is hello"),
            };
        };
        match command {
            Command::Hello(_) => self.error(job, ErrorCode::BadRequest, "hello was already answered"),
            Command::Cancel => {
                match &self.running {
                    Some(running) if running.job == job => {
                        info!("job {job}: cancel asked");
                        running.cancel.store(true, Ordering::Relaxed);
                    }
                    _ => debug!("job {job}: cancel for no running job"),
                }
                Ok(())
            }
            Command::Shutdown => {
                info!("shutdown asked");
                self.stop_job();
                self.write(&FromHelper::Accepted(Accepted { job }))?;
                Err(Exit::Done)
            }
            Command::Unknown { type_name, .. } => self.error(
                job,
                ErrorCode::Unsupported,
                &format!("no command {}", cut(&type_name, 64)),
            ),
            command @ (Command::Probe(_)
            | Command::Thumbnail(_)
            | Command::Transcode(_)
            | Command::Compose(_)
            | Command::Waveform(_)
            | Command::Pcm(_)) => self.start(job, command, context),
        }
    }

    fn hello(&mut self, job: u64, hello: &ClientHello) -> Flow {
        let ours = (proto::MIN_PROTOCOL_VERSION, proto::PROTOCOL_VERSION);
        let Some(version) = proto::negotiate(ours, (hello.min_protocol, hello.protocol)) else {
            error!(
                "mr-moqui speaks protocol {} to {}, this helper {} to {}",
                hello.min_protocol, hello.protocol, ours.0, ours.1
            );
            self.error(
                job,
                ErrorCode::Version,
                &format!("this helper speaks protocol {} to {}", ours.0, ours.1),
            )?;
            return Err(Exit::Version);
        };
        info!(
            "hello from {} {}, protocol {version}",
            cut(&hello.client, 40),
            cut(&hello.client_version, 40)
        );
        if let Some(mb) = hello.memory_limit_mb {
            if self.options.apply_limits {
                match sandbox::set_memory_limit(mb) {
                    Ok(how) => info!("memory limit {mb} MiB: {how}"),
                    Err(err) => warn!("memory limit {mb} MiB not set: {err}"),
                }
            }
        }
        let caps = Capabilities::find();
        if cfg!(feature = "h264") && !(caps.encodes("libx264") && caps.encodes("aac")) {
            warn!("built for H.264, but its FFmpeg has no libx264 or no aac encoder");
        }
        let mut hwaccels = Vec::new();
        let mut hw_h264 = None;
        if cfg!(feature = "h264") {
            for (accel, encoder) in av::HW_ENCODERS {
                if hw_h264.is_none() && hello.hwaccel.iter().any(|allowed| allowed == accel) {
                    if av::encoder_works(encoder) {
                        info!("hardware encoder {encoder} works ({accel})");
                        hwaccels.push(accel.to_string());
                        hw_h264 = Some(encoder.to_string());
                    } else {
                        info!("hardware encoder {encoder} is not available ({accel})");
                    }
                }
            }
        }
        let mut admin = Vec::new();
        for preset in &hello.presets {
            match presets::check_admin(preset, &caps) {
                Ok(()) => admin.push(preset.clone()),
                Err(reason) => warn!("admin preset {} left out: {reason}", cut(&preset.name, MAX_NAME)),
            }
        }
        let mut encoders = caps.encoders.clone();
        encoders.extend(hw_h264.clone());
        let context = Context {
            caps: caps.clone(),
            hw_h264,
            admin,
            threads: av::job_threads(hello.threads),
        };
        let presets = context.preset_names();
        self.context = Some(Arc::new(context));
        self.write(&FromHelper::Hello(HelperHello {
            job,
            protocol: version,
            helper: HELPER_NAME.to_string(),
            helper_version: env!("CARGO_PKG_VERSION").to_string(),
            ffmpeg: clean(&av::ffmpeg_version(), MAX_NAME),
            decoders: caps.decoders,
            encoders,
            hwaccels,
            presets,
        }))
    }

    /// A job on a thread of its own, or `busy`.
    fn start(&mut self, job: u64, command: Command, context: Arc<Context>) -> Flow {
        let mut busy = lock(&self.busy);
        if let Some(running) = *busy {
            drop(busy);
            debug!("job {job}: busy with job {running}");
            return self.error(job, ErrorCode::Busy, "another job is running");
        }
        // A job that ended but whose end the loop has not read yet: its thread is done or about to be, and is left to
        // finish on its own.
        drop(self.running.take());
        *busy = Some(job);
        drop(busy);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            job,
            command,
            context,
            roots: self.options.roots.clone(),
            interval: self.options.progress_interval,
            hold: self.options.hold_jobs,
            cancel: cancel.clone(),
            out: self.out.clone(),
            busy: self.busy.clone(),
            tx: self.tx.clone(),
        };
        match thread::Builder::new()
            .name(format!("media-job-{job}"))
            .spawn(move || worker.run())
        {
            Ok(handle) => {
                self.running = Some(Running { job, cancel, handle });
                Ok(())
            }
            Err(err) => {
                *lock(&self.busy) = None;
                error!("job {job}: no thread: {err}");
                self.error(job, ErrorCode::Internal, "the helper could not start the job")
            }
        }
    }

    /// The running job cancelled, and waited for a little so it removes its temporary output.
    fn stop_job(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        running.cancel.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + self.options.cancel_grace;
        while !running.handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if running.handle.is_finished() {
            let _ = running.handle.join();
        } else {
            warn!("job {} did not stop within its grace", running.job);
        }
    }
}

/// A job's thread: runs it, writes its last line and clears the busy flag under one lock.
struct Worker {
    job: u64,
    command: Command,
    context: Arc<Context>,
    roots: Vec<std::path::PathBuf>,
    interval: Duration,
    hold: bool,
    cancel: Arc<AtomicBool>,
    out: Out,
    busy: Arc<Mutex<Option<u64>>>,
    tx: SyncSender<Event>,
}

impl Worker {
    fn run(self) {
        let started = Instant::now();
        let type_name = self.command.type_name().to_string();
        let mut job = Job::new(
            self.job,
            self.cancel.clone(),
            self.out.clone(),
            self.interval,
            self.hold,
            self.context.threads,
        );
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            execute(&mut job, &self.command, &self.roots, &self.context)
        }));
        let line = match outcome {
            Ok(Ok(line)) => {
                info!(
                    "job {}: {type_name} done in {} ms",
                    self.job,
                    started.elapsed().as_millis()
                );
                line
            }
            Ok(Err(err)) => {
                warn!("job {}: {type_name} failed: {err}", self.job);
                FromHelper::error(Some(self.job), err.code(), err.message())
            }
            Err(_) => {
                error!("job {}: {type_name} panicked", self.job);
                FromHelper::error(Some(self.job), ErrorCode::Internal, "the job failed inside the helper")
            }
        };
        let mut busy = lock(&self.busy);
        let written = self.out.write(&line);
        *busy = None;
        drop(busy);
        // Never blocking: a full channel means the loop is reading lines, and it finds standard output closed (if it
        // is) at its next write; a job it has not seen end is replaced by the next one it starts.
        let _ = self.tx.try_send(Event::JobEnded {
            job: self.job,
            output_closed: !written,
        });
    }
}

/// A job's command run: its answer, or why it failed.
fn execute(job: &mut Job, command: &Command, roots: &[std::path::PathBuf], context: &Context) -> JobResult<FromHelper> {
    let dirs = command
        .dirs()
        .ok_or_else(|| JobError::Internal("a command with no directories is not a job".to_string()))?;
    let files = JobFiles::resolve(dirs, roots)?;
    Ok(match command {
        Command::Probe(request) => FromHelper::Probed(probe::run(job, &files, request)?),
        Command::Thumbnail(request) => FromHelper::Thumbnailed(picture::thumbnail(job, &files, request)?),
        Command::Transcode(request) => FromHelper::Encoded(transcode::run(job, &files, request, context)?),
        Command::Compose(request) => FromHelper::Encoded(compose::run(job, &files, request, context)?),
        Command::Waveform(request) => FromHelper::Peaks(audio::waveform(job, &files, request)?),
        Command::Pcm(request) => FromHelper::Encoded(audio::pcm(job, &files, request)?),
        _ => return Err(JobError::Unsupported("not a job this helper runs".to_string())),
    })
}

/// Standard input's reader: lines, bounded, until the end.
fn spawn_input(input: Box<dyn Read + Send>, tx: SyncSender<Event>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(input);
        loop {
            match proto::read_line(&mut reader) {
                Ok(ReadLine::Eof) | Err(_) => {
                    let _ = tx.send(Event::InputClosed);
                    return;
                }
                Ok(line) => {
                    if tx.send(Event::Input(line)).is_err() {
                        return;
                    }
                }
            }
        }
    });
}
