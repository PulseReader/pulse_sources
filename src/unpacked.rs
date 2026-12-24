use std::{
    collections::HashMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

use pulse_core::{Problem, ProblemKind};

use crate::decode::decoder;

pub const LIMIT: u64 = 2 * 1024 * 1024 * 1024;

const CHUNK: usize = 256 * 1024;
const LOCK: &str = "lock";

pub struct Unpacked {
    base: PathBuf,
    limit: u64,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    own: Option<Own>,
    copies: HashMap<String, Kept>,
    made: u64,
    clock: u64,
}

struct Own {
    folder: PathBuf,
    _lock: File,
}

struct Kept {
    path: PathBuf,
    size: u64,
    used: u64,
}

impl Default for Unpacked {
    fn default() -> Self {
        Self::new()
    }
}

impl Unpacked {
    pub fn new() -> Self {
        Self::at(std::env::temp_dir().join("PulseReader"), LIMIT)
    }

    pub fn at(base: impl Into<PathBuf>, limit: u64) -> Self {
        let base = base.into();
        if base.exists() {
            let _ = sweep(&base);
        }
        Self {
            base,
            limit,
            state: Mutex::default(),
        }
    }

    pub fn copy(
        &self,
        key: &str,
        name: &str,
        packed: impl FnOnce() -> Result<Box<dyn Read>, Problem>,
    ) -> Result<(File, u64), Problem> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.clock += 1;
        let now = state.clock;
        if let Some(kept) = state.copies.get_mut(key) {
            kept.used = now;
            if let Ok(file) = File::open(&kept.path) {
                return Ok((file, kept.size));
            }
            state.copies.remove(key);
        }
        let folder = self
            .folder(&mut state)
            .map_err(|error| failed(name, &error))?;
        state.made += 1;
        let path = folder.join(state.made.to_string());
        let size = self
            .unpack(&mut state, name, packed()?, &path)
            .inspect_err(|_| {
                let _ = fs::remove_file(&path);
            })?;
        let file = File::open(&path).map_err(|error| failed(name, &error))?;
        let kept = Kept {
            path,
            size,
            used: now,
        };
        state.copies.insert(key.into(), kept);
        Ok((file, size))
    }

    fn folder(&self, state: &mut State) -> io::Result<PathBuf> {
        if let Some(own) = &state.own {
            if own.folder.is_dir() {
                return Ok(own.folder.clone());
            }
            state.own = None;
            state.copies.clear();
        }
        private(&self.base)?;
        let guard = lock_file(&self.base.join(LOCK))?;
        guard.lock()?;
        let mut n = 0;
        let folder = loop {
            let folder = self.base.join(format!("{}-{n}", std::process::id()));
            match DirBuilder::new().mode(0o700).create(&folder) {
                Ok(()) => break folder,
                Err(error) if error.kind() == ErrorKind::AlreadyExists => n += 1,
                Err(error) => return Err(error),
            }
        };
        let lock = lock_file(&folder.join(LOCK))?;
        lock.try_lock()?;
        state.own = Some(Own {
            folder: folder.clone(),
            _lock: lock,
        });
        Ok(folder)
    }

    fn unpack(
        &self,
        state: &mut State,
        name: &str,
        packed: Box<dyn Read>,
        path: &Path,
    ) -> Result<u64, Problem> {
        let mut plain = decoder(name, packed).map_err(|_| broken(name))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| failed(name, &error))?;
        let mut held: u64 = state.copies.values().map(|kept| kept.size).sum();
        let mut buffer = vec![0; CHUNK];
        let mut size = 0;
        loop {
            let read = match plain.read(&mut buffer) {
                Ok(0) => return Ok(size),
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return Err(broken(name)),
            };
            size += read as u64;
            if size > self.limit {
                return Err(Problem::new(
                    ProblemKind::Unreadable,
                    format!("{name} is too big to unpack."),
                    "Unpack it yourself, then add the unpacked file.",
                ));
            }
            while held + size > self.limit {
                let oldest = state
                    .copies
                    .iter()
                    .min_by_key(|(_, kept)| kept.used)
                    .map(|(key, _)| key.clone());
                let Some(gone) = oldest.and_then(|key| state.copies.remove(&key)) else {
                    break;
                };
                held -= gone.size;
                let _ = fs::remove_file(gone.path);
            }
            file.write_all(&buffer[..read])
                .map_err(|error| failed(name, &error))?;
        }
    }
}

impl Drop for Unpacked {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = &state.own {
            let _ = fs::remove_dir_all(&own.folder);
        }
    }
}

fn broken(name: &str) -> Problem {
    Problem::new(
        ProblemKind::Unreadable,
        format!("{name} can’t be unpacked."),
        "Check that the file is whole.",
    )
}

fn failed(name: &str, error: &io::Error) -> Problem {
    if error.kind() == ErrorKind::StorageFull {
        Problem::new(
            ProblemKind::DiskFull,
            format!("There isn’t room to unpack {name}."),
            "Free some disk space and try again.",
        )
    } else {
        Problem::new(
            ProblemKind::Unreadable,
            format!("{name} can’t be unpacked into the temporary folder."),
            "Check that the temporary folder can be written to.",
        )
    }
}

fn private(folder: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(folder) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let found = fs::symlink_metadata(folder)?;
            let mine = unsafe { libc::geteuid() };
            if !found.is_dir() || found.uid() != mine {
                return Err(ErrorKind::PermissionDenied.into());
            }
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700))
        }
        Err(error) => Err(error),
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

fn sweep(base: &Path) -> io::Result<()> {
    private(base)?;
    let guard = lock_file(&base.join(LOCK))?;
    guard.lock()?;
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let folder = entry.path();
        if lock_file(&folder.join(LOCK))?.try_lock().is_ok() {
            let _ = fs::remove_dir_all(folder);
        }
    }
    Ok(())
}
