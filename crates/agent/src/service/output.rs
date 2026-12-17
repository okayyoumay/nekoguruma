//! The result file of a one-shot service run (`identity --service` and `register --service`,
//! design 6.7): a service has no console, so the line the command prints on standard output in a
//! console goes to the file the installer names with `--output`.
//!
//! The file is created after the installation file is read and before the key, a lock or a
//! connection, and only when nothing is at the path (a link counts as something, and is not
//! followed): a file left by an earlier run, or one that something else put there, is never taken
//! for this run's result. The command's line is written and synced when it succeeds; when it
//! fails, or the line cannot be written, the file is removed again. Only a run that ends with 0
//! vouches for the file: a run that is killed, or a removal that fails (a failure is logged), can
//! leave an empty file behind, which the installer deletes before it runs the command again.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The result file, created and still empty.
#[derive(Debug)]
pub struct OutputFile {
    path: PathBuf,
    /// `None` once the result is written and the file kept.
    file: Option<File>,
}

impl OutputFile {
    /// Creates the file at `path`. Anything already at the path, a link included, is
    /// [`io::ErrorKind::AlreadyExists`].
    pub fn create(path: &Path) -> io::Result<OutputFile> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // FILE_FLAG_OPEN_REPARSE_POINT: a reparse point at the path is the name itself, not
            // its target, so it exists and the creation fails.
            options.custom_flags(0x0020_0000);
        }
        let file = options.open(path)?;
        Ok(OutputFile {
            path: path.to_owned(),
            file: Some(file),
        })
    }

    /// The path the file was created at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `line` and a newline, syncs the file and keeps it. On an error the file is removed.
    pub fn finish(mut self, line: &str) -> io::Result<()> {
        let Some(mut file) = self.file.take() else {
            unreachable!("finish takes the file once, by value")
        };
        let written = file
            .write_all(line.as_bytes())
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.sync_all());
        drop(file);
        if written.is_err() {
            remove(&self.path);
        }
        written
    }
}

/// Removes the file at `path`, logging a failure: the file is then left empty.
fn remove(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        tracing::warn!(%error, "the --output file of a failed run cannot be removed");
    }
}

impl Drop for OutputFile {
    /// A file whose result was never written is removed: the command failed.
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            drop(file);
            remove(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_file_holds_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        let output = OutputFile::create(&path).unwrap();
        output.finish(r#"{"fingerprint":"ab"}"#).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"fingerprint\":\"ab\"}\n"
        );
    }

    #[test]
    fn an_unfinished_file_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        drop(OutputFile::create(&path).unwrap());
        let gone = std::fs::symlink_metadata(&path).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_file_already_there_is_refused_and_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.json");
        std::fs::write(&path, "earlier").unwrap();
        let error = OutputFile::create(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "earlier");
    }

    /// A dangling link at the path is not followed: nothing is created at its target.
    #[cfg(unix)]
    #[test]
    fn a_link_at_the_path_is_refused_and_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let path = dir.path().join("result.json");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let error = OutputFile::create(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        let target_gone = std::fs::symlink_metadata(&target).unwrap_err();
        assert_eq!(target_gone.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_missing_directory_is_an_error_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing").join("result.json");
        let error = OutputFile::create(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let missing = std::fs::symlink_metadata(dir.path().join("missing")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }
}
