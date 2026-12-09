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

//! A job's files, checked by the helper itself. The protocol already refused a line whose paths are relative, have
//! `..` or lie outside the job's directories by their text; here the real paths count:
//!
//! - every directory of the job is resolved (links followed) and must be a directory, inside one of the helper's
//!   roots when it has them;
//! - an input is resolved and must be a regular file inside an input directory or the work directory, so a link out
//!   of them is refused; it is opened by its resolved path without following a link at its end, and read through an
//!   [`InputFile`] that stops at the length it had when opened and fails every read once the job is cancelled; one
//!   over the job's `max_input_bytes` is bad input, refused before FFmpeg reads a byte;
//! - an output's directory is resolved and must be the work directory or inside it; the file is written under a
//!   temporary name made with `create_new` (never through an existing file or link) and renamed when complete
//!   ([`OutputFile`]); dropped before that, the temporary file is removed.
//!
//! Nothing here logs or answers a path: errors name the rule broken.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use moqui_media::proto::JobDirs;

use super::job::{JobError, JobResult};

/// A job's directories, resolved.
#[derive(Clone, Debug)]
pub struct JobFiles {
    inputs: Vec<PathBuf>,
    work: PathBuf,
    declared: JobDirs,
}

fn refused(rule: &str) -> JobError {
    JobError::Refused(rule.to_string())
}

/// A path as the job gave it: text with no NUL (FFmpeg's and the system's calls cannot take one), absolute.
fn given(path: &str) -> JobResult<&Path> {
    if path.is_empty() || path.contains('\0') {
        return Err(refused("a path is empty or has a NUL"));
    }
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(refused("a path is not absolute"));
    }
    Ok(path)
}

/// Inside `dir` and not `dir` itself.
fn within(path: &Path, dir: &Path) -> bool {
    path != dir && path.starts_with(dir)
}

impl JobFiles {
    /// The job's directories resolved, each inside one of `roots` when there are roots.
    pub fn resolve(dirs: &JobDirs, roots: &[PathBuf]) -> JobResult<JobFiles> {
        let resolve_dir = |dir: &str| -> JobResult<PathBuf> {
            let real = fs::canonicalize(given(dir)?).map_err(|_| refused("a job's directory does not exist"))?;
            if !real.is_dir() {
                return Err(refused("a job's directory is not a directory"));
            }
            if !roots.is_empty() && !roots.iter().any(|root| real == *root || within(&real, root)) {
                return Err(refused("a job's directory is outside the helper's roots"));
            }
            Ok(real)
        };
        let inputs = dirs
            .inputs
            .iter()
            .map(|dir| resolve_dir(dir))
            .collect::<JobResult<Vec<_>>>()?;
        let work = resolve_dir(&dirs.work)?;
        Ok(JobFiles {
            inputs,
            work,
            declared: dirs.clone(),
        })
    }

    /// The real path of an input: a regular file inside an input directory or the work directory.
    pub fn input_path(&self, path: &str) -> JobResult<PathBuf> {
        let path = given(path)?;
        if !self.declared.holds_input(&path.to_string_lossy()) {
            return Err(refused("an input is outside the job's directories"));
        }
        let real = match fs::canonicalize(path) {
            Ok(real) => real,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Err(JobError::BadInput("the input does not exist".to_string()))
            }
            Err(_) => return Err(refused("an input cannot be resolved")),
        };
        if !self
            .inputs
            .iter()
            .chain(std::iter::once(&self.work))
            .any(|dir| within(&real, dir))
        {
            return Err(refused("an input links outside the job's directories"));
        }
        let meta = fs::metadata(&real).map_err(|_| refused("an input cannot be read"))?;
        if !meta.is_file() {
            return Err(refused("an input is not a regular file"));
        }
        Ok(real)
    }

    /// An input opened for reading, its reads failing once `cancel` is set.
    pub fn open_input(&self, path: &str, cancel: Arc<AtomicBool>) -> JobResult<InputFile> {
        let real = self.input_path(path)?;
        let file = open_no_follow(&real).map_err(|_| refused("an input cannot be opened"))?;
        let meta = file.metadata().map_err(|_| refused("an input cannot be read"))?;
        if !meta.is_file() {
            return Err(refused("an input is not a regular file"));
        }
        if self.declared.max_input_bytes.is_some_and(|most| meta.len() > most) {
            return Err(JobError::BadInput(format!(
                "the input is {} bytes, over the job's limit of {}",
                meta.len(),
                self.declared.max_input_bytes.unwrap_or(0)
            )));
        }
        Ok(InputFile {
            file,
            len: meta.len(),
            pos: 0,
            cancel,
        })
    }

    /// Where an output goes: its name in its real directory, the work directory or one inside it.
    pub fn output_path(&self, path: &str) -> JobResult<PathBuf> {
        let path = given(path)?;
        if !self.declared.holds_output(&path.to_string_lossy()) {
            return Err(refused("an output is outside the job's work directory"));
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(refused("an output has no file name"));
        };
        let parent = fs::canonicalize(parent).map_err(|_| refused("an output's directory does not exist"))?;
        if parent != self.work && !within(&parent, &self.work) {
            return Err(refused("an output's directory links outside the work directory"));
        }
        let real = parent.join(name);
        if real.is_dir() {
            return Err(refused("an output is a directory"));
        }
        Ok(real)
    }

    /// An output's temporary file, created new.
    pub fn create_output(&self, path: &str, job: u64) -> JobResult<OutputFile> {
        let real = self.output_path(path)?;
        OutputFile::create(real, job)
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

/// An input as FFmpeg reads it: no further than its length when opened, and every read an error once the job is
/// cancelled (FFmpeg then stops wherever it is).
pub struct InputFile {
    file: File,
    len: u64,
    pos: u64,
    cancel: Arc<AtomicBool>,
}

impl InputFile {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Read for InputFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let left = self.len.saturating_sub(self.pos);
        let want = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let read = self.file.read(&mut buf[..want])?;
        self.pos += read as u64;
        Ok(read)
    }
}

impl Seek for InputFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other("cancelled"));
        }
        let target = match pos {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
            SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
        };
        let Some(target) = target else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a seek before the start"));
        };
        self.pos = self.file.seek(SeekFrom::Start(target))?;
        Ok(self.pos)
    }
}

/// An output being written: a temporary file beside where it goes, renamed there by [`OutputFile::commit`], removed
/// when dropped before.
pub struct OutputFile {
    path: PathBuf,
    temp: PathBuf,
    file: Option<File>,
    done: bool,
}

impl OutputFile {
    fn create(path: PathBuf, job: u64) -> JobResult<OutputFile> {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let temp = path.with_file_name(format!(
            ".{}.part-{}-{job}",
            crate::log::cut(&name, 100),
            std::process::id()
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&temp)
            .map_err(|_| refused("an output cannot be created in the work directory"))?;
        Ok(OutputFile {
            path,
            temp,
            file: Some(file),
            done: false,
        })
    }

    /// The file to write, for a writer that takes it whole (FFmpeg's muxer); none after it was taken.
    pub fn take_file(&mut self) -> Option<File> {
        self.file.take()
    }

    /// Bytes written straight in (a picture, raw PCM).
    pub fn write_all(&mut self, bytes: &[u8]) -> JobResult<()> {
        match self.file.as_mut() {
            Some(file) => file
                .write_all(bytes)
                .map_err(|err| JobError::Internal(format!("an output was not written: {}", err.kind()))),
            None => Err(JobError::Internal("an output's file was already taken".to_string())),
        }
    }

    /// The finished file renamed into place; its size.
    pub fn commit(mut self) -> JobResult<u64> {
        if let Some(file) = self.file.take() {
            file.sync_all()
                .map_err(|err| JobError::Internal(format!("an output was not written: {}", err.kind())))?;
        }
        let bytes = fs::metadata(&self.temp)
            .map_err(|_| JobError::Internal("an output disappeared".to_string()))?
            .len();
        fs::rename(&self.temp, &self.path)
            .map_err(|err| JobError::Internal(format!("an output was not renamed into place: {}", err.kind())))?;
        self.done = true;
        Ok(bytes)
    }
}

impl Drop for OutputFile {
    fn drop(&mut self) {
        if !self.done {
            drop(self.file.take());
            let _ = fs::remove_file(&self.temp);
        }
    }
}

#[cfg(test)]
#[path = "files_tests.rs"]
mod tests;
