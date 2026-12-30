use std::{
    ffi::CString,
    fs::{self, File, Metadata},
    io::{self, ErrorKind, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use pulse_core::{FileInfo, FileSet, Kept, Millis, Place, Problem, ProblemKind, Reader, base_name};

use crate::{Unpacked, decode::compressed, watch::Watch};

#[derive(Clone, Default)]
pub struct LocalFiles {
    unpacked: Arc<Unpacked>,
}

impl LocalFiles {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn unpacking_into(unpacked: Arc<Unpacked>) -> Self {
        Self { unpacked }
    }
}

impl Place for LocalFiles {
    fn list(&self, folder: &str) -> Result<Vec<FileInfo>, Problem> {
        list(folder, |_| true).map_err(|error| refused(folder, &error))
    }

    fn reader(&self, set: &FileSet) -> Result<Box<dyn Reader>, Problem> {
        let folder = set
            .files
            .first()
            .and_then(|file| Path::new(&file.path).parent())
            .ok_or_else(|| gone(&set.name))?;
        Ok(Box::new(LocalReader {
            watch: Watch::new(folder.join(&set.name)),
            folder: folder.to_path_buf(),
            name: set.name.clone(),
            unpacked: self.unpacked.clone(),
            copy: None,
        }))
    }
}

struct LocalReader {
    folder: PathBuf,
    name: String,
    unpacked: Arc<Unpacked>,
    copy: Option<(FileInfo, File, u64)>,
    watch: Watch,
}

impl LocalReader {
    fn open(&self, file: &FileInfo) -> Result<Option<(File, Metadata)>, Problem> {
        let same = |found: &Metadata| file.identity.is_none_or(|identity| found.ino() == identity);
        let at = |path: &Path| -> Result<Option<(File, Metadata)>, Problem> {
            let opened = File::open(path).and_then(|open| {
                let found = open.metadata()?;
                Ok((open, found))
            });
            match opened {
                Ok((open, found)) => Ok((found.is_file() && same(&found)).then_some((open, found))),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(error) => Err(refused(&path.to_string_lossy(), &error)),
            }
        };
        if let Some(found) = at(Path::new(&file.path))? {
            return Ok(Some(found));
        }
        let Some(identity) = file.identity else {
            return Ok(None);
        };
        let Ok(entries) = fs::read_dir(&self.folder) else {
            return Ok(None);
        };
        let moved = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| fs::metadata(path).is_ok_and(|found| found.ino() == identity));
        match moved {
            Some(path) => at(&path),
            None => Ok(None),
        }
    }

    fn unpack(&mut self, file: &FileInfo) -> Result<Option<(&File, u64)>, Problem> {
        let held = self.copy.as_ref().is_some_and(|(of, _, _)| {
            of.identity == file.identity && of.size == file.size && of.modified == file.modified
        });
        if !held {
            let Some((packed, found)) = self.open(file)? else {
                return Ok(None);
            };
            let key = format!(
                "{}:{}:{}:{}:{}",
                found.dev(),
                found.ino(),
                found.len(),
                found.mtime(),
                found.mtime_nsec()
            );
            let (open, size) = self
                .unpacked
                .copy(&key, &file.name, || Ok(Box::new(packed) as Box<dyn Read>))?;
            self.copy = Some((file.clone(), open, size));
        }
        Ok(self.copy.as_ref().map(|(_, open, size)| (open, *size)))
    }
}

impl Reader for LocalReader {
    fn files(&mut self) -> Result<Vec<FileInfo>, Problem> {
        let folder = self.folder.to_string_lossy().into_owned();
        match list(&folder, |name| base_name(name) == self.name) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            listed => listed.map_err(|error| refused(&folder, &error)),
        }
    }

    fn read(&mut self, file: &FileInfo, from: u64, into: &mut [u8]) -> Result<usize, Problem> {
        let live = file.name == self.name;
        let read = if compressed(&file.name) {
            self.unpack(file)?.map(|(copy, _)| copy.read_at(into, from))
        } else {
            self.open(file)?.map(|(open, _)| open.read_at(into, from))
        };
        match read {
            Some(read) => read.map_err(|error| refused(&file.path, &error)),
            None if live => Ok(0),
            None => Err(gone(&file.name)),
        }
    }

    fn wait(&mut self, longest: Duration) {
        self.watch.wait(longest);
    }

    fn hold(&mut self, file: &FileInfo) -> Result<Option<Arc<dyn Kept>>, Problem> {
        if compressed(&file.name) {
            return Ok(None);
        }
        let open = self.open(file)?;
        Ok(open.map(|(open, _)| Arc::new(open) as Arc<dyn Kept>))
    }

    fn unpacked_size(&mut self, file: &FileInfo) -> Result<Option<u64>, Problem> {
        if !compressed(&file.name) {
            return Ok(None);
        }
        match self.unpack(file)? {
            Some((_, size)) => Ok(Some(size)),
            None => Err(gone(&file.name)),
        }
    }
}

fn list(folder: &str, wanted: impl Fn(&str) -> bool) -> io::Result<Vec<FileInfo>> {
    let folder = Path::new(if folder.is_empty() { "." } else { folder });
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !wanted(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(found) = fs::metadata(&path) else {
            continue;
        };
        if !found.is_file() {
            continue;
        }
        files.push(FileInfo {
            can_read: readable(&path),
            path: path.to_string_lossy().into_owned(),
            name,
            size: found.len(),
            modified: millis(&found),
            identity: Some(found.ino()),
        });
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

fn readable(path: &Path) -> bool {
    CString::new(path.as_os_str().as_bytes())
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::R_OK) == 0 })
}

fn millis(found: &Metadata) -> Option<Millis> {
    let since = found.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(since.as_millis() as Millis)
}

fn gone(name: &str) -> Problem {
    Problem::new(
        ProblemKind::NotFound,
        format!("{name} is no longer there."),
        "Open the log again to reload it.",
    )
}

fn refused(path: &str, error: &io::Error) -> Problem {
    let (kind, what, next) = match error.kind() {
        ErrorKind::NotFound => (
            ProblemKind::NotFound,
            "isn’t there",
            "Check that it still exists.",
        ),
        ErrorKind::PermissionDenied => (
            ProblemKind::NotAllowed,
            "can’t be opened",
            "Check its permissions, or give PulseReader access in System Settings.",
        ),
        _ => (
            ProblemKind::Unreadable,
            "can’t be read",
            "Check the disk and try again.",
        ),
    };
    Problem::new(kind, format!("{path} {what}."), next)
}
