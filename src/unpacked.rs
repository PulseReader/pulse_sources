use std::{
    collections::{HashMap, HashSet},
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
};

use pulse_core::{Problem, ProblemKind};

use crate::decode::decoder;

pub const LIMIT: u64 = 2 * 1024 * 1024 * 1024;

const CHUNK: usize = 256 * 1024;
const LOCK: &str = "lock";
const TRIES: u32 = 64;

pub struct Unpacked {
    base: PathBuf,
    limit: u64,
    state: Mutex<State>,
    done: Condvar,
}

#[derive(Default)]
struct State {
    own: Option<Own>,
    copies: HashMap<String, Kept>,
    making: HashSet<String>,
    total: u64,
    pending: u64,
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
        let user = unsafe { libc::geteuid() };
        Self::at(folder_in(&std::env::temp_dir(), user), LIMIT)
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
            done: Condvar::new(),
        }
    }

    pub fn copy(
        &self,
        key: &str,
        name: &str,
        packed: impl FnOnce() -> Result<Box<dyn Read>, Problem>,
    ) -> Result<(File, u64), Problem> {
        self.keep(key, name, || {
            decoder(name, packed()?).map_err(|_| broken(name))
        })
    }

    pub fn keep(
        &self,
        key: &str,
        name: &str,
        plain: impl FnOnce() -> Result<Box<dyn Read>, Problem>,
    ) -> Result<(File, u64), Problem> {
        let mut state = self.lock();
        loop {
            if let Some(found) = found(&mut state, key) {
                return Ok(found);
            }
            if !state.making.contains(key) {
                break;
            }
            state = self
                .done
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        let folder = self
            .folder(&mut state)
            .map_err(|error| failed(name, &error))?;
        state.made += 1;
        let path = folder.join(state.made.to_string());
        state.making.insert(key.into());
        drop(state);
        let mut making = Making {
            unpacked: self,
            key,
            path,
            written: 0,
            kept: false,
        };
        making.write(name, plain()?)?;
        let file = File::open(&making.path).map_err(|error| failed(name, &error))?;
        let size = making.written;
        let mut state = self.lock();
        state.clock += 1;
        let kept = Kept {
            path: making.path.clone(),
            size,
            used: state.clock,
        };
        state.pending = state.pending.saturating_sub(size);
        state.total += size;
        if let Some(old) = state.copies.insert(key.into(), kept) {
            state.total = state.total.saturating_sub(old.size);
            let _ = fs::remove_file(old.path);
        }
        making.kept = true;
        drop(state);
        Ok((file, size))
    }

    pub fn holds(&self, key: &str) -> bool {
        let state = self.lock();
        state.copies.contains_key(key) || state.making.contains(key)
    }

    pub fn find(&self, key: &str) -> Option<(File, u64)> {
        found(&mut self.lock(), key)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn make_room(&self, state: &mut State) {
        while state.total + state.pending > self.limit {
            let oldest = state
                .copies
                .iter()
                .min_by_key(|(_, kept)| kept.used)
                .map(|(key, _)| key.clone());
            let Some(gone) = oldest.and_then(|key| state.copies.remove(&key)) else {
                break;
            };
            state.total = state.total.saturating_sub(gone.size);
            let _ = fs::remove_file(gone.path);
        }
    }

    fn folder(&self, state: &mut State) -> io::Result<PathBuf> {
        if let Some(own) = &state.own {
            if own.folder.is_dir() {
                return Ok(own.folder.clone());
            }
            state.own = None;
            state.copies.clear();
            state.total = 0;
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
}

struct Making<'a> {
    unpacked: &'a Unpacked,
    key: &'a str,
    path: PathBuf,
    written: u64,
    kept: bool,
}

impl Making<'_> {
    fn write(&mut self, name: &str, mut plain: Box<dyn Read>) -> Result<(), Problem> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.path)
            .map_err(|error| failed(name, &error))?;
        let mut buffer = vec![0; CHUNK];
        loop {
            let read = match plain.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(read) => read,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(reason(name, &error)),
            };
            if self.written + read as u64 > self.unpacked.limit {
                return Err(Problem::new(
                    ProblemKind::Unreadable,
                    format!("{name} is too big to unpack."),
                    "Unpack it yourself, then add the unpacked file.",
                ));
            }
            self.written += read as u64;
            let mut state = self.unpacked.lock();
            state.pending += read as u64;
            self.unpacked.make_room(&mut state);
            drop(state);
            file.write_all(&buffer[..read])
                .map_err(|error| failed(name, &error))?;
        }
    }
}

impl Drop for Making<'_> {
    fn drop(&mut self) {
        let mut state = self.unpacked.lock();
        state.making.remove(self.key);
        if !self.kept {
            state.pending = state.pending.saturating_sub(self.written);
            let _ = fs::remove_file(&self.path);
        }
        drop(state);
        self.unpacked.done.notify_all();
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

fn found(state: &mut State, key: &str) -> Option<(File, u64)> {
    state.clock += 1;
    let now = state.clock;
    let kept = state.copies.get_mut(key)?;
    kept.used = now;
    if let Ok(file) = File::open(&kept.path) {
        return Some((file, kept.size));
    }
    if let Some(gone) = state.copies.remove(key) {
        state.total = state.total.saturating_sub(gone.size);
    }
    None
}

fn reason(name: &str, error: &io::Error) -> Problem {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<Problem>())
        .cloned()
        .unwrap_or_else(|| broken(name))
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

fn folder_in(temp: &Path, user: u32) -> PathBuf {
    let private =
        fs::metadata(temp).is_ok_and(|found| found.uid() == user && found.mode() & 0o022 == 0);
    let first = if private {
        "PulseReader".to_string()
    } else {
        format!("PulseReader-{user}")
    };
    let usable = |folder: &PathBuf| match fs::symlink_metadata(folder) {
        Ok(held) => held.is_dir() && held.uid() == user,
        Err(error) => error.kind() == ErrorKind::NotFound,
    };
    (0..TRIES)
        .map(|n| match n {
            0 => temp.join(&first),
            n => temp.join(format!("{first}-{n}")),
        })
        .find(usable)
        .unwrap_or_else(|| temp.join(&first))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &'static str) -> impl FnOnce() -> Result<Box<dyn Read>, Problem> {
        move || Ok(Box::new(value.as_bytes()) as Box<dyn Read>)
    }

    #[test]
    fn plain_copies_are_kept_once_and_the_oldest_make_room() {
        let base = std::env::temp_dir().join(format!("pulse_sources-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let unpacked = Unpacked::at(&base, 10);
        assert_eq!(unpacked.keep("a", "a", text("12345")).unwrap().1, 5);
        assert!(unpacked.holds("a"));
        assert_eq!(unpacked.keep("a", "a", text("other")).unwrap().1, 5);
        assert_eq!(unpacked.keep("b", "b", text("123")).unwrap().1, 3);
        assert!(unpacked.find("a").is_some());
        assert_eq!(unpacked.keep("c", "c", text("1234")).unwrap().1, 4);
        assert!(unpacked.find("b").is_none());
        assert!(unpacked.find("a").is_some() && unpacked.find("c").is_some());
        assert!(unpacked.keep("d", "d", text("123456789012")).is_err());
        assert!(!unpacked.holds("d"));
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_reason_from_the_source_is_passed_on() {
        struct Fails;
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other(Problem::new(
                    ProblemKind::ConnectionLost,
                    "Lost.",
                    "",
                )))
            }
        }
        let base = std::env::temp_dir().join(format!("pulse_sources-why-{}", std::process::id()));
        let unpacked = Unpacked::at(&base, 100);
        for name in ["a", "a.gz"] {
            let problem = unpacked
                .copy(name, "a.gz", || Ok(Box::new(Fails) as Box<dyn Read>))
                .unwrap_err();
            assert_eq!(problem.kind, ProblemKind::ConnectionLost, "{name}");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn each_user_of_a_shared_temporary_folder_gets_their_own() {
        let user = unsafe { libc::geteuid() };
        let temp = std::env::temp_dir().join(format!("pulse_sources-temp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        let open_to = |mode| fs::set_permissions(&temp, fs::Permissions::from_mode(mode)).unwrap();

        open_to(0o700);
        assert_eq!(folder_in(&temp, user), temp.join("PulseReader"));

        open_to(0o1777);
        let own = temp.join(format!("PulseReader-{user}"));
        assert_eq!(folder_in(&temp, user), own);
        private(&own).unwrap();
        assert_eq!(fs::metadata(&own).unwrap().mode() & 0o777, 0o700);
        assert_eq!(folder_in(&temp, user), own);

        fs::remove_dir(&own).unwrap();
        std::os::unix::fs::symlink(&temp, &own).unwrap();
        let next = temp.join(format!("PulseReader-{user}-1"));
        assert_eq!(folder_in(&temp, user), next);
        assert!(private(&own).is_err());
        fs::remove_dir_all(&temp).unwrap();
    }
}
