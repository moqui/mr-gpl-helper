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

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use moqui_media::proto::JobDirs;

use super::*;

/// A directory of its own under the system's temporary directory, removed when dropped.
struct Temp(PathBuf);

impl Temp {
    fn new() -> Temp {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "mr-gpl-helper-files-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        for dir in ["in", "work", "out"] {
            fs::create_dir_all(path.join(dir)).unwrap();
        }
        Temp(path)
    }

    fn dirs(&self) -> JobDirs {
        JobDirs {
            inputs: vec![self.s("in")],
            work: self.s("work"),
            max_input_bytes: None,
        }
    }

    fn s(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn no_cancel() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[test]
fn directories_must_exist_and_lie_within_the_roots() {
    let temp = Temp::new();
    assert!(JobFiles::resolve(&temp.dirs(), &[]).is_ok());
    let root = fs::canonicalize(temp.0.join("work")).unwrap();
    assert!(matches!(
        JobFiles::resolve(&temp.dirs(), &[root]),
        Err(JobError::Refused(_))
    ));
    let root = fs::canonicalize(&temp.0).unwrap();
    assert!(JobFiles::resolve(&temp.dirs(), &[root]).is_ok());
    let missing = JobDirs {
        inputs: vec![temp.s("nowhere")],
        work: temp.s("work"),
        max_input_bytes: None,
    };
    assert!(matches!(JobFiles::resolve(&missing, &[]), Err(JobError::Refused(_))));
}

#[test]
fn an_input_is_a_regular_file_inside_the_jobs_directories() {
    let temp = Temp::new();
    fs::write(temp.0.join("in/a.wav"), b"abc").unwrap();
    fs::write(temp.0.join("out/secret.wav"), b"secret").unwrap();
    let files = JobFiles::resolve(&temp.dirs(), &[]).unwrap();
    assert!(files.input_path(&temp.s("in/a.wav")).is_ok());
    assert!(matches!(
        files.input_path(&temp.s("out/secret.wav")),
        Err(JobError::Refused(_))
    ));
    assert!(matches!(
        files.input_path(&temp.s("in/missing.wav")),
        Err(JobError::BadInput(_))
    ));
    assert!(matches!(files.input_path(&temp.s("in")), Err(JobError::Refused(_))));
    assert!(matches!(files.input_path("relative.wav"), Err(JobError::Refused(_))));
    let nul = format!("{}\0x", temp.s("in/a.wav"));
    assert!(matches!(files.input_path(&nul), Err(JobError::Refused(_))));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(temp.0.join("out/secret.wav"), temp.0.join("in/link.wav")).unwrap();
        assert!(matches!(
            files.input_path(&temp.s("in/link.wav")),
            Err(JobError::Refused(_))
        ));
        // A link that stays inside is followed.
        std::os::unix::fs::symlink(temp.0.join("in/a.wav"), temp.0.join("in/inside.wav")).unwrap();
        assert!(files.input_path(&temp.s("in/inside.wav")).is_ok());
        fs::create_dir(temp.0.join("in/sub")).unwrap();
        std::os::unix::fs::symlink(temp.0.join("in/sub"), temp.0.join("in/dirlink")).unwrap();
        assert!(matches!(
            files.input_path(&temp.s("in/dirlink")),
            Err(JobError::Refused(_))
        ));
    }
}

#[test]
fn an_input_reads_to_its_length_and_stops_when_cancelled() {
    let temp = Temp::new();
    fs::write(temp.0.join("in/a.bin"), b"0123456789").unwrap();
    let files = JobFiles::resolve(&temp.dirs(), &[]).unwrap();
    let cancel = no_cancel();
    let mut input = files.open_input(&temp.s("in/a.bin"), cancel.clone()).unwrap();
    assert_eq!(input.len(), 10);
    // Grown after it was opened: still read to the length it had.
    fs::write(temp.0.join("in/a.bin"), b"0123456789abcdef").unwrap();
    let mut all = Vec::new();
    input.read_to_end(&mut all).unwrap();
    assert_eq!(all.len(), 10);
    assert_eq!(input.seek(SeekFrom::End(-3)).unwrap(), 7);
    assert!(input.seek(SeekFrom::Current(-100)).is_err());
    cancel.store(true, Ordering::Relaxed);
    assert!(input.read(&mut [0u8; 4]).is_err());
    assert!(input.seek(SeekFrom::Start(0)).is_err());
}

#[test]
fn an_output_is_renamed_into_place_or_removed() {
    let temp = Temp::new();
    let files = JobFiles::resolve(&temp.dirs(), &[]).unwrap();
    let mut output = files.create_output(&temp.s("work/a.jpg"), 1).unwrap();
    output.write_all(b"jpeg").unwrap();
    assert_eq!(output.commit().unwrap(), 4);
    assert_eq!(fs::read(temp.0.join("work/a.jpg")).unwrap(), b"jpeg");
    let mut output = files.create_output(&temp.s("work/b.jpg"), 2).unwrap();
    output.write_all(b"partial").unwrap();
    drop(output);
    let names: Vec<_> = fs::read_dir(temp.0.join("work"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from("a.jpg")]);
    assert!(matches!(
        files.create_output(&temp.s("out/c.jpg"), 3),
        Err(JobError::Refused(_))
    ));
    assert!(matches!(
        files.create_output(&temp.s("work/missing/c.jpg"), 3),
        Err(JobError::Refused(_))
    ));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(temp.0.join("out"), temp.0.join("work/escape")).unwrap();
        assert!(matches!(
            files.create_output(&temp.s("work/escape/c.jpg"), 4),
            Err(JobError::Refused(_))
        ));
        assert!(!temp.0.join("out/c.jpg").exists());
    }
}

#[test]
fn an_input_over_the_jobs_limit_is_bad_input() {
    let temp = Temp::new();
    fs::write(temp.0.join("in/a.bin"), b"0123456789").unwrap();
    let mut dirs = temp.dirs();
    dirs.max_input_bytes = Some(10);
    let files = JobFiles::resolve(&dirs, &[]).unwrap();
    assert!(files.open_input(&temp.s("in/a.bin"), no_cancel()).is_ok());
    dirs.max_input_bytes = Some(9);
    let files = JobFiles::resolve(&dirs, &[]).unwrap();
    assert!(matches!(
        files.open_input(&temp.s("in/a.bin"), no_cancel()),
        Err(JobError::BadInput(_))
    ));
}
