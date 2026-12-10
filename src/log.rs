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

//! The helper's log: standard error only (standard output is the protocol), one line per entry, each cut to
//! [`MAX_LOG_LINE`] bytes, and at most [`MAX_PER_SECOND`] lines a second, so a flood from a radio cannot fill the
//! disk of whoever keeps the log. mr-moqui keeps these lines as the radio's log (Mesh-Helper.md, the boundary).
//!
//! Nothing secret is logged: no channel key, no private key, no message text, no line of the protocol whole. Callers
//! log what happened and its size or id, never the bytes.

use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The most bytes of one log line.
pub const MAX_LOG_LINE: usize = 400;
/// The most lines in one second; the rest are counted and the count logged once the second is over.
pub const MAX_PER_SECOND: u64 = 50;

static VERBOSE: AtomicBool = AtomicBool::new(false);
/// The second the current count is for, and the lines written and dropped in it.
static SECOND: AtomicU64 = AtomicU64::new(0);
static WRITTEN: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

/// Debug lines are written only when verbose.
pub fn set_verbose(verbose: bool) {
    VERBOSE.store(verbose, Ordering::Relaxed);
}

/// Writes one line, cut and rate-limited. Used through the `debug!`, `info!`, `warn!` and `error!` macros.
pub fn write(level: Level, args: fmt::Arguments<'_>) {
    if level == Level::Debug && !VERBOSE.load(Ordering::Relaxed) {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut stderr = std::io::stderr().lock();
    if SECOND.swap(now, Ordering::Relaxed) != now {
        WRITTEN.store(0, Ordering::Relaxed);
        let dropped = DROPPED.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            let _ = writeln!(
                stderr,
                "WARN moqui-gpl-helper: {dropped} log lines dropped over the limit"
            );
        }
    }
    if WRITTEN.fetch_add(1, Ordering::Relaxed) >= MAX_PER_SECOND {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let text = cut(&args.to_string(), MAX_LOG_LINE);
    // One line each: a newline inside (from a radio's string) would forge another entry.
    let text = text.replace(['\n', '\r'], " ");
    let _ = writeln!(stderr, "{} moqui-gpl-helper: {text}", level.as_str());
}

/// At most `max` bytes of `text`, cut on a character boundary.
pub fn cut(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[macro_export]
macro_rules! debug {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Debug, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Info, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Warn, format_args!($($arg)*)) };
}

#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => { $crate::log::write($crate::log::Level::Error, format_args!($($arg)*)) };
}
