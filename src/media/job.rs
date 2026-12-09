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

//! What a job's code shares: its error, its cancel flag and its progress lines.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use moqui_media::proto::{ErrorCode, FromHelper, Progress};

use super::sandbox;
use super::session::Out;

/// Why a job failed. The message is the helper's own words: a rule, a size, FFmpeg's fixed text for an error; never
/// a path, a name or anything the file holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    /// A file outside the job's directories, a link out of them, or something not a regular file.
    Refused(String),
    /// The input is not media this helper reads: truncated, corrupt, refused by its demuxers, or with no stream of
    /// the kind asked for.
    BadInput(String),
    /// A command, a preset or a parameter this helper does not offer.
    Unsupported(String),
    /// An encoder or a muxer this build lacks.
    NotAvailable(String),
    Cancelled,
    Internal(String),
}

impl JobError {
    pub fn code(&self) -> ErrorCode {
        match self {
            JobError::Refused(_) => ErrorCode::Refused,
            JobError::BadInput(_) => ErrorCode::BadInput,
            JobError::Unsupported(_) => ErrorCode::Unsupported,
            JobError::NotAvailable(_) => ErrorCode::NotAvailable,
            JobError::Cancelled => ErrorCode::Cancelled,
            JobError::Internal(_) => ErrorCode::Internal,
        }
    }

    /// The message on the line: no control characters, at most 200 bytes.
    pub fn message(&self) -> String {
        let text = match self {
            JobError::Refused(text)
            | JobError::BadInput(text)
            | JobError::Unsupported(text)
            | JobError::NotAvailable(text)
            | JobError::Internal(text) => text.as_str(),
            JobError::Cancelled => "the job was cancelled",
        };
        clean(text, 200)
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code(), self.message())
    }
}

pub type JobResult<T> = Result<T, JobError>;

/// `text` with every control character a space, cut to at most `max` bytes on a character boundary.
pub fn clean(text: &str, max: usize) -> String {
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    crate::log::cut(&text, max)
}

/// A running job: its id, its cancel flag, and where its progress goes.
pub struct Job {
    pub id: u64,
    cancel: Arc<AtomicBool>,
    out: Out,
    interval: Duration,
    last: Option<Instant>,
    /// Tests only (feature `fake`): the job waits at its first [`Job::hold`] until cancelled.
    hold: bool,
    /// The threads its decoders and encoders use.
    threads: usize,
}

impl Job {
    pub(super) fn new(
        id: u64,
        cancel: Arc<AtomicBool>,
        out: Out,
        interval: Duration,
        hold: bool,
        threads: usize,
    ) -> Job {
        Job {
            id,
            cancel,
            out,
            interval,
            last: None,
            hold,
            threads,
        }
    }

    /// The threads its decoders and encoders use (the hello's, bounded).
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Tests only (feature `fake`, [`super::Options::hold_jobs`]): waits here, sending progress, until the job is
    /// cancelled, so a test can send a second job or a cancel while one surely runs. Nothing in other builds.
    pub fn hold(&mut self) {
        if !cfg!(feature = "fake") || !self.hold {
            return;
        }
        self.hold = false;
        while !self.cancelled() {
            self.last = None;
            self.progress(1, None);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The flag the job's input reads check, so a cancel stops FFmpeg inside a read too.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// `Err(Cancelled)` once the job is cancelled: checked between packets and frames.
    pub fn check(&self) -> JobResult<()> {
        if self.cancelled() {
            Err(JobError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// An FFmpeg error as the job's: cancelled when the flag is set (a read the flag stopped), else `as_error`.
    pub fn ff(&self, as_error: fn(String) -> JobError, what: &str, err: ffmpeg_next::Error) -> JobError {
        if self.cancelled() {
            JobError::Cancelled
        } else {
            as_error(format!("{what}: {err}"))
        }
    }

    /// A progress line, at most one per interval (the first always): `processed_ms` of `total_ms` done.
    pub fn progress(&mut self, processed_ms: u64, total_ms: Option<u64>) {
        let now = Instant::now();
        if self.last.is_some_and(|last| now.duration_since(last) < self.interval) {
            return;
        }
        self.last = Some(now);
        let fraction = total_ms
            .filter(|total| *total > 0)
            .map(|total| (processed_ms as f64 / total as f64).clamp(0.0, 1.0) as f32);
        let written = self.out.write(&FromHelper::Progress(Progress {
            job: self.id,
            fraction,
            processed_ms,
            memory_bytes: sandbox::resident_bytes(),
        }));
        // mr-moqui is gone: no one wants the rest.
        if !written {
            self.cancel.store(true, Ordering::Relaxed);
        }
    }
}
