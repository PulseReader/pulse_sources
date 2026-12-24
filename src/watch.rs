use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, RecvTimeoutError, sync_channel},
    thread,
    time::{Duration, Instant},
};

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};

const GAP: Duration = Duration::from_millis(30);

pub(crate) struct Watch {
    path: PathBuf,
    held: Option<Held>,
    woke: Instant,
}

struct Held {
    file: u64,
    changed: Receiver<()>,
    _watcher: RecommendedWatcher,
}

impl Watch {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            held: None,
            woke: Instant::now(),
        }
    }

    pub fn wait(&mut self, longest: Duration) {
        let started = Instant::now();
        if let Some(left) = GAP.checked_sub(self.woke.elapsed()) {
            thread::sleep(left.min(longest));
        }
        self.follow();
        let left = longest.saturating_sub(started.elapsed());
        match self
            .held
            .as_ref()
            .map(|held| held.changed.recv_timeout(left))
        {
            Some(Ok(()) | Err(RecvTimeoutError::Timeout)) => {}
            Some(Err(RecvTimeoutError::Disconnected)) | None => {
                self.held = None;
                thread::sleep(longest.saturating_sub(started.elapsed()));
            }
        }
        self.woke = Instant::now();
    }

    fn follow(&mut self) {
        let Ok(found) = fs::metadata(&self.path) else {
            return;
        };
        if self.held.as_ref().map(|held| held.file) != Some(found.ino()) {
            self.held = hold(&self.path, found.ino());
        }
    }
}

fn hold(path: &Path, file: u64) -> Option<Held> {
    let (send, changed) = sync_channel(1);
    let _ = send.try_send(());
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|event| !matches!(event.kind, EventKind::Access(_))) {
            let _ = send.try_send(());
        }
    })
    .ok()?;
    watcher.watch(path, RecursiveMode::NonRecursive).ok()?;
    Some(Held {
        file,
        changed,
        _watcher: watcher,
    })
}
