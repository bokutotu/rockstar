//! Shared OS watch registration and recovery, independent of UI and document state.
//! All filesystem access and backend calls run on the worker, never the UI thread.
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

pub(crate) type DirIdentity = (u64, u64);

pub(crate) fn dir_identity(path: &Path) -> std::io::Result<DirIdentity> {
    let meta = fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

const EVENT_CAPACITY: usize = 256;
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) struct WatchTargets {
    pub directories: HashSet<PathBuf>,
}

pub(crate) enum WatchUpdate {
    Changed(Event),
    Rescan,
    Error(String),
}

enum Command {
    Targets(WatchTargets),
    Recheck,
    Event(notify::Result<Event>),
    Wake,
    Stop,
}

static DISABLE_OS_WATCHER: AtomicBool = AtomicBool::new(false);

pub(crate) fn disable_os_watcher_for_tests() {
    DISABLE_OS_WATCHER.store(true, Ordering::Relaxed);
}

pub(crate) fn os_watcher_disabled() -> bool {
    DISABLE_OS_WATCHER.load(Ordering::Relaxed)
}

pub(crate) struct FsWatch {
    commands: mpsc::Sender<Command>,
    _inert_updates: Option<async_channel::Sender<WatchUpdate>>,
}

impl FsWatch {
    pub(crate) fn new() -> (Self, async_channel::Receiver<WatchUpdate>) {
        let (commands, requests) = mpsc::channel();
        let (updates, receiver) = async_channel::bounded(EVENT_CAPACITY);
        if DISABLE_OS_WATCHER.load(Ordering::Relaxed) {
            return (
                Self {
                    commands,
                    _inert_updates: Some(updates),
                },
                receiver,
            );
        }
        let worker_commands = commands.clone();
        std::thread::spawn(move || run_worker(requests, worker_commands, updates));
        (
            Self {
                commands,
                _inert_updates: None,
            },
            receiver,
        )
    }

    pub(crate) fn set_targets(&self, targets: WatchTargets) {
        let _ = self.commands.send(Command::Targets(targets));
    }

    pub(crate) fn recheck(&self) {
        let _ = self.commands.send(Command::Recheck);
    }
}

impl Drop for FsWatch {
    fn drop(&mut self) {
        // Explicit shutdown: the backend callback also holds a command sender.
        // Never join here, since backend shutdown can block the UI thread.
        let _ = self.commands.send(Command::Stop);
    }
}

struct Worker {
    commands: mpsc::Sender<Command>,
    queued_events: Arc<AtomicUsize>,
    overflow: Arc<AtomicBool>,
    updates: async_channel::Sender<WatchUpdate>,
    targets: HashSet<PathBuf>,
    registered: HashMap<PathBuf, DirIdentity>,
    watcher: Option<RecommendedWatcher>,
    degraded: bool,
    rescan_pending: bool,
    error_pending: Option<String>,
}

fn run_worker(
    requests: mpsc::Receiver<Command>,
    commands: mpsc::Sender<Command>,
    updates: async_channel::Sender<WatchUpdate>,
) {
    let mut worker = Worker {
        commands,
        queued_events: Arc::new(AtomicUsize::new(0)),
        overflow: Arc::new(AtomicBool::new(false)),
        updates,
        targets: HashSet::new(),
        registered: HashMap::new(),
        watcher: None,
        degraded: false,
        rescan_pending: false,
        error_pending: None,
    };
    let mut retry_at: Option<Instant> = None;
    loop {
        let first = match retry_at {
            Some(deadline) => {
                match requests.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(command) => Some(command),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match requests.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            },
        };
        if worker.updates.is_closed() {
            break;
        }
        let mut sync = false;
        let mut reset = false;
        // Coalesce target changes and resets, but keep progressing during event storms.
        for command in first
            .into_iter()
            .chain(requests.try_iter().take(EVENT_CAPACITY - 1))
        {
            match command {
                Command::Stop => return,
                Command::Wake => {}
                Command::Targets(targets) => {
                    if worker.targets != targets.directories {
                        worker.targets = targets.directories;
                        sync = true;
                    }
                }
                Command::Recheck => {
                    // Reuse the healthy watcher when every target still resolves to
                    // the exact same watched directory path and (dev, ino). Only
                    // rebuild and trigger a worker rescan if coverage degraded or an
                    // inode/path changed.
                    if !worker.targets.is_empty() && !worker.registrations_healthy() {
                        sync = true;
                        reset = true;
                        worker.rescan_pending = true;
                    }
                }
                Command::Event(event) => {
                    worker.queued_events.fetch_sub(1, Ordering::Relaxed);
                    match event {
                        Ok(event) => {
                            let (needs_sync, invalidated) = worker.handle_event(event);
                            sync |= needs_sync;
                            reset |= invalidated;
                        }
                        Err(error) => {
                            worker.report_error(error.to_string());
                            sync = true;
                            reset = true;
                        }
                    }
                }
            }
        }
        if worker.overflow.swap(false, Ordering::Relaxed) {
            sync = true;
            reset = true;
            worker.rescan_pending = true;
        }
        if retry_at.is_some_and(|deadline| Instant::now() >= deadline) {
            if worker.degraded {
                sync = true;
                reset = true;
                worker.rescan_pending = true;
            }
            retry_at = None;
        }
        if sync {
            worker.sync(reset);
        }
        worker.flush_updates();
        if worker.degraded || worker.rescan_pending || worker.error_pending.is_some() {
            retry_at.get_or_insert_with(|| Instant::now() + RETRY_INTERVAL);
        } else {
            retry_at = None;
        }
    }
}

impl Worker {
    fn handle_event(&mut self, event: Event) -> (bool, bool) {
        if event.need_rescan()
            || event.paths.is_empty()
            || matches!(event.kind, EventKind::Any | EventKind::Other)
        {
            self.rescan_pending = true;
            return (true, true);
        }
        let removed = matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        let topology = removed || matches!(event.kind, EventKind::Create(_));
        let invalidated = removed
            && event.paths.iter().any(|path| {
                self.registered
                    .keys()
                    .any(|directory| directory.starts_with(path))
            });
        // A watch on a surviving ancestor must move back down as missing
        // directories are recreated, without waiting for a consumer to resubscribe.
        let sync = invalidated
            || (topology
                && event.paths.iter().any(|path| {
                    self.targets
                        .iter()
                        .any(|directory| directory.starts_with(path))
                }));
        if !self.rescan_pending
            && let Err(async_channel::TrySendError::Full(_)) =
                self.updates.try_send(WatchUpdate::Changed(event))
        {
            // Backend events are still processed; only the consumer missed
            // changes. Retain a rescan until its queue has room again.
            self.rescan_pending = true;
        }
        (sync, invalidated)
    }

    fn registrations_healthy(&self) -> bool {
        if self.degraded || self.watcher.is_none() {
            return false;
        }
        let mut desired = HashMap::with_capacity(self.targets.len());
        for path in &self.targets {
            let Ok(directory) = existing_directory(path) else {
                return false;
            };
            let Ok(id) = dir_identity(&directory) else {
                return false;
            };
            desired.insert(directory, id);
        }
        desired == self.registered
    }

    fn sync(&mut self, reset: bool) {
        if self.targets.is_empty() {
            self.watcher = None;
            self.registered.clear();
            self.degraded = false;
            self.rescan_pending = false;
            self.error_pending = None;
            return;
        }
        if reset {
            self.watcher = None;
            self.registered.clear();
            self.rescan_pending = true;
        }
        let mut desired = HashSet::new();
        let mut error = None;
        for path in &self.targets {
            match existing_directory(path) {
                Ok(directory) => {
                    desired.insert(directory);
                }
                Err(message) => error = Some(message),
            }
        }
        if self.watcher.is_none() && !desired.is_empty() {
            let commands = self.commands.clone();
            let queued = self.queued_events.clone();
            let overflow = self.overflow.clone();
            match notify::recommended_watcher(move |event: notify::Result<Event>| {
                if event.as_ref().is_ok_and(|event| {
                    !event.need_rescan() && matches!(event.kind, EventKind::Access(_))
                }) {
                    return;
                }
                // Bound the event part of the queue without blocking the backend.
                // Control commands, especially shutdown, must always be accepted.
                if queued
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                        (count < EVENT_CAPACITY).then_some(count + 1)
                    })
                    .is_err()
                {
                    if !overflow.swap(true, Ordering::Relaxed) {
                        let _ = commands.send(Command::Wake);
                    }
                    return;
                }
                if commands.send(Command::Event(event)).is_err() {
                    queued.fetch_sub(1, Ordering::Relaxed);
                }
            }) {
                Ok(watcher) => self.watcher = Some(watcher),
                Err(failure) => error = Some(failure.to_string()),
            }
        }
        if let Some(watcher) = &mut self.watcher {
            let stale: Vec<PathBuf> = self
                .registered
                .iter()
                .filter(|(path, id)| {
                    !desired.contains(*path)
                        || dir_identity(path).ok().as_ref() != Some(*id)
                })
                .map(|(path, _)| path.clone())
                .collect();
            for path in stale {
                if let Err(failure) = watcher.unwatch(&path)
                    && !matches!(failure.kind, notify::ErrorKind::WatchNotFound)
                {
                    error = Some(format!("{}: {failure}", path.display()));
                }
                self.registered.remove(&path);
                self.rescan_pending = true;
            }
            for path in desired
                .iter()
                .filter(|path| !self.registered.contains_key(*path))
                .cloned()
                .collect::<Vec<_>>()
            {
                let before = dir_identity(&path);
                match watcher.watch(&path, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        let after = dir_identity(&path);
                        match (before, after) {
                            (Ok(a), Ok(b)) if a == b => {
                                self.registered.insert(path, b);
                            }
                            _ => {
                                // Directory was replaced concurrently during watch();
                                // drop the stale registration and mark degraded to retry.
                                let _ = watcher.unwatch(&path);
                                error = Some(format!(
                                    "{}: directory changed during watch registration",
                                    path.display()
                                ));
                            }
                        }
                        // Close the read/traversal-to-registration gap.
                        self.rescan_pending = true;
                    }
                    Err(failure) => error = Some(format!("{}: {failure}", path.display())),
                }
            }
        }
        if let Some(error) = error {
            self.report_error(error);
        } else {
            self.degraded = false;
        }
    }

    fn report_error(&mut self, error: String) {
        if !self.degraded {
            self.error_pending = Some(error);
        }
        self.degraded = true;
        self.rescan_pending = true;
    }

    fn flush_updates(&mut self) {
        // Never block on the UI receiver, including when it is no longer polled.
        if let Some(error) = self.error_pending.take()
            && let Err(async_channel::TrySendError::Full(WatchUpdate::Error(error))) =
                self.updates.try_send(WatchUpdate::Error(error))
        {
            self.error_pending = Some(error);
        }
        if self.rescan_pending && self.updates.try_send(WatchUpdate::Rescan).is_ok() {
            self.rescan_pending = false;
        }
    }
}

fn existing_directory(path: &Path) -> Result<PathBuf, String> {
    for ancestor in path.ancestors() {
        match fs::metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => return Ok(ancestor.to_path_buf()),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => return Err(format!("{}: {error}", ancestor.display())),
        }
    }
    Err(format!(
        "No existing directory to watch for {}",
        path.display()
    ))
}
