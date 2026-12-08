//! One OS watch registration per directory, shared by all diff sessions in a window.
//! Filesystem discovery and backend registration never run on the UI thread.
use super::{DiffSession, DiffSessionBecameVisible, git, model::RepositoryWatchTarget};
use crate::fs_watch::{DirIdentity, dir_identity};
use anyhow::{Context as _, Result, ensure};
use gpui_kit::{
    Context, Entity, EntityId, Task, WeakEntity, Window,
    component::{WindowExt as _, notification::Notification},
};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncKind {
    TrackedOnly,
    Full,
}

impl SyncKind {
    fn merge(self, other: Self) -> Self {
        if matches!(self, Self::Full) || matches!(other, Self::Full) {
            Self::Full
        } else {
            Self::TrackedOnly
        }
    }
}

struct WatchedRepository {
    target: RepositoryWatchTarget,
    sessions: Vec<WeakEntity<DiffSession>>,
    covered: bool,
    pending_attach_catchup: bool,
    pending_activation: bool,
}

struct WatchCommand {
    targets: Vec<RepositoryWatchTarget>,
    sync_roots: HashMap<PathBuf, SyncKind>,
    invalidated: HashSet<PathBuf>,
    reset: bool,
}

enum Message {
    Event(notify::Result<Event>),
    Registered {
        status: Result<(), String>,
        changed: bool,
        synced_roots: Vec<PathBuf>,
    },
}

pub(crate) struct DiffWatches {
    commands: mpsc::Sender<WatchCommand>,
    _inert_senders: Option<(async_channel::Sender<Message>, async_channel::Sender<()>)>,
    repositories: HashMap<PathBuf, WatchedRepository>,
    changed: HashSet<PathBuf>,
    pending_sync: HashMap<PathBuf, SyncKind>,
    invalidated: HashSet<PathBuf>,
    debounce: Option<Task<()>>,
    overflow: Arc<AtomicBool>,
    degraded: bool,
    retry: Option<Task<()>>,
}

impl DiffWatches {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (sender, receiver) = async_channel::bounded(256);
        let (overflow_tx, overflow_rx) = async_channel::bounded::<()>(1);
        let (commands, requests) = mpsc::channel();
        let overflow = Arc::new(AtomicBool::new(false));
        let worker_overflow = overflow.clone();
        let inert_senders = if crate::fs_watch::os_watcher_disabled() {
            Some((sender, overflow_tx))
        } else {
            std::thread::spawn(move || watch_worker(requests, sender, worker_overflow, overflow_tx));
            None
        };
        cx.spawn_in(window, async move |this, cx| {
            loop {
                enum Wake {
                    Msg(Option<Message>),
                    Overflow,
                }
                let wake = futures_lite::future::or(
                    async { Wake::Msg(receiver.recv().await.ok()) },
                    async {
                        if overflow_rx.recv().await.is_ok() {
                            Wake::Overflow
                        } else {
                            std::future::pending().await
                        }
                    },
                )
                .await;
                let msg = match wake {
                    Wake::Msg(Some(m)) => Some(m),
                    Wake::Msg(None) => break,
                    Wake::Overflow => None,
                };
                if this
                    .update_in(cx, |this, window, cx| {
                        if let Some(message) = msg {
                            match message {
                                Message::Event(Ok(event)) => this.handle_event(event, cx),
                                Message::Event(Err(error)) => {
                                    this.report_error(error.to_string(), window, cx);
                                    this.restart(cx);
                                }
                                Message::Registered {
                                    status,
                                    changed,
                                    synced_roots,
                                } => {
                                    let ok = status.is_ok();
                                    match status {
                                        Ok(()) => {
                                            this.degraded = false;
                                            this.retry = None;
                                        }
                                        Err(error) => this.report_error(error, window, cx),
                                    }
                                    if changed {
                                        // A second discovery pass closes the traversal/registration
                                        // gap for newly covered roots. Hold catch-up invalidation
                                        // until registration stabilizes so opening performs one
                                        // coalesced refresh rather than repeated refreshes.
                                        let mut any = false;
                                        for root in synced_roots {
                                            if let Some(repo) = this.repositories.get_mut(&root) {
                                                repo.covered = false;
                                                repo.pending_attach_catchup = true;
                                                this.queue_sync(&root, SyncKind::Full);
                                                any = true;
                                            }
                                        }
                                        if any {
                                            this.sync_directories(false);
                                        }
                                    } else {
                                        for root in synced_roots {
                                            let should_invalidate =
                                                if let Some(repo) = this.repositories.get_mut(&root)
                                                {
                                                    if ok {
                                                        repo.covered = true;
                                                    }
                                                    std::mem::take(&mut repo.pending_attach_catchup)
                                                } else {
                                                    false
                                                };
                                            if should_invalidate {
                                                this.invalidate(&root, cx);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if this.overflow.swap(false, Ordering::AcqRel) {
                            this.restart(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() || this.repositories.is_empty() {
                return;
            }
            if this.degraded {
                this.rescan(cx);
                return;
            }
            let mut visible_roots = Vec::new();
            for (root, repo) in &mut this.repositories {
                let any_visible = repo
                    .sessions
                    .iter()
                    .filter_map(WeakEntity::upgrade)
                    .any(|session| session.read(cx).is_visible());
                if any_visible {
                    repo.pending_activation = false;
                    visible_roots.push(root.clone());
                } else {
                    repo.pending_activation = true;
                }
            }
            if !visible_roots.is_empty() {
                for root in &visible_roots {
                    this.queue_sync(root, SyncKind::Full);
                }
                this.sync_directories(false);
                for root in &visible_roots {
                    this.invalidate(root, cx);
                }
            }
        })
        .detach();
        Self {
            commands,
            _inert_senders: inert_senders,
            repositories: HashMap::new(),
            changed: HashSet::new(),
            pending_sync: HashMap::new(),
            invalidated: HashSet::new(),
            debounce: None,
            overflow,
            degraded: false,
            retry: None,
        }
    }

    fn queue_sync(&mut self, root: &Path, kind: SyncKind) {
        self.pending_sync
            .entry(root.to_path_buf())
            .and_modify(|existing| *existing = existing.merge(kind))
            .or_insert(kind);
    }

    fn schedule_retry(&mut self, cx: &mut Context<Self>) {
        if self.retry.is_some() || !self.degraded || self.repositories.is_empty() {
            return;
        }
        self.retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let _ = this.update(cx, |this, cx| {
                this.retry = None;
                if this.overflow.swap(false, Ordering::AcqRel) {
                    this.restart(cx);
                } else if this.degraded && !this.repositories.is_empty() {
                    this.rescan(cx);
                    this.schedule_retry(cx);
                }
            });
        }));
    }

    pub(crate) fn attach(
        &mut self,
        target: RepositoryWatchTarget,
        session: &Entity<DiffSession>,
        cx: &mut Context<Self>,
    ) {
        let root = target.worktree.clone();
        let id = session.entity_id();
        let repository =
            self.repositories
                .entry(root.clone())
                .or_insert_with(|| WatchedRepository {
                    target: target.clone(),
                    sessions: Vec::new(),
                    covered: false,
                    pending_attach_catchup: false,
                    pending_activation: false,
                });
        if repository
            .sessions
            .iter()
            .any(|session| session.entity_id() == id)
        {
            return;
        }
        let already_covered = repository.covered && repository.target == target;
        repository.target = target;
        repository.sessions.push(session.downgrade());
        if !already_covered {
            repository.covered = false;
            repository.pending_attach_catchup = true;
        }
        let owner = cx.entity().downgrade();
        let release_root = root.clone();
        session.update(cx, |session, cx| {
            cx.on_release(move |_, cx| {
                let _ = owner.update(cx, |owner, _| owner.detach(&release_root, id));
            })
            .detach();
            // When attaching to an already-covered repository, catch up only this
            // session without walking directories again.
            if already_covered {
                session.invalidate(cx);
            }
        });
        let visible_root = root.clone();
        cx.subscribe(session, move |this, _, _: &DiffSessionBecameVisible, cx| {
            let pending = this
                .repositories
                .get_mut(&visible_root)
                .is_some_and(|repo| std::mem::take(&mut repo.pending_activation));
            if pending {
                this.queue_sync(&visible_root, SyncKind::Full);
                this.sync_directories(false);
                this.invalidate(&visible_root, cx);
            }
        })
        .detach();
        if !already_covered {
            self.queue_sync(&root, SyncKind::Full);
            self.sync_directories(false);
        }
    }

    fn detach(&mut self, root: &Path, id: EntityId) {
        if let Some(repository) = self.repositories.get_mut(root) {
            repository
                .sessions
                .retain(|session| session.entity_id() != id);
            if !repository.sessions.is_empty() {
                return;
            }
        }
        self.repositories.remove(root);
        self.changed.remove(root);
        self.pending_sync.remove(root);
        self.sync_directories(false);
    }

    fn report_error(&mut self, error: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.repositories.is_empty() {
            self.degraded = false;
            self.retry = None;
            return;
        }
        if !self.degraded {
            window.push_notification(Notification::error(format!("Diff watcher: {error}")), cx);
        }
        self.degraded = true;
        self.schedule_retry(cx);
    }

    fn handle_event(&mut self, event: Event, cx: &mut Context<Self>) {
        if event.need_rescan() || event.paths.is_empty() || matches!(event.kind, EventKind::Other) {
            self.restart(cx);
            return;
        }
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        let topology = matches!(
            event.kind,
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        let removed = matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        );
        let mut relevant = false;
        let mut sync_updates: Vec<(PathBuf, SyncKind)> = Vec::new();
        for (root, repository) in &self.repositories {
            for path in &event.paths {
                if repository.target.is_index_path(path) {
                    // Index writes (e.g. git add/restore) can change tracked paths under
                    // ignored directories without altering worktree directory topology.
                    relevant = true;
                    self.changed.insert(root.clone());
                    sync_updates.push((root.clone(), SyncKind::TrackedOnly));
                    continue;
                }
                if !repository.target.affects(path) {
                    continue;
                }
                relevant = true;
                self.changed.insert(root.clone());
                let is_metadata = repository.target.metadata_changed(path);
                let needs_full = if is_metadata {
                    repository.target.metadata_needs_full_sync(path, topology)
                } else {
                    topology
                        || path
                            .file_name()
                            .is_some_and(|name| name == ".gitignore" || name == ".git")
                };
                if needs_full {
                    sync_updates.push((root.clone(), SyncKind::Full));
                    if removed && !is_metadata {
                        self.invalidated.insert(path.clone());
                    }
                }
            }
        }
        for (root, kind) in sync_updates {
            self.queue_sync(&root, kind);
        }
        if relevant && self.debounce.is_none() {
            // A fixed batching window also makes progress during a continuous stream
            // of saves, instead of postponing the refresh indefinitely.
            self.debounce = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.debounce = None;
                    if !this.pending_sync.is_empty() {
                        this.sync_directories(false);
                    }
                    for root in std::mem::take(&mut this.changed) {
                        this.invalidate(&root, cx);
                    }
                });
            }));
        }
    }

    fn invalidate(&self, root: &Path, cx: &mut Context<Self>) {
        if let Some(repository) = self.repositories.get(root) {
            for session in &repository.sessions {
                if let Some(session) = session.upgrade() {
                    session.update(cx, |session, cx| session.invalidate(cx));
                }
            }
        }
    }

    fn invalidate_all(&self, cx: &mut Context<Self>) {
        for root in self.repositories.keys() {
            self.invalidate(root, cx);
        }
    }

    fn sync_directories(&mut self, reset: bool) {
        if self.repositories.is_empty() {
            self.degraded = false;
            self.retry = None;
            self.pending_sync.clear();
        }
        let sync_roots = if reset {
            self.pending_sync.clear();
            self.repositories
                .keys()
                .map(|root| (root.clone(), SyncKind::Full))
                .collect()
        } else {
            std::mem::take(&mut self.pending_sync)
        };
        let _ = self.commands.send(WatchCommand {
            targets: self
                .repositories
                .values()
                .map(|repository| repository.target.clone())
                .collect(),
            sync_roots,
            invalidated: std::mem::take(&mut self.invalidated),
            reset,
        });
    }

    fn rescan(&mut self, cx: &mut Context<Self>) {
        for root in self.repositories.keys().cloned().collect::<Vec<_>>() {
            self.queue_sync(&root, SyncKind::Full);
        }
        self.sync_directories(false);
        self.invalidate_all(cx);
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        for repo in self.repositories.values_mut() {
            repo.covered = false;
        }
        self.sync_directories(true);
        self.invalidate_all(cx);
    }
}

impl RepositoryWatchTarget {
    fn is_index_path(&self, path: &Path) -> bool {
        [&self.git_dir, &self.common_dir]
            .into_iter()
            .any(|directory| {
                let Ok(relative) = path.strip_prefix(directory) else {
                    return false;
                };
                relative == Path::new("index")
            })
    }

    fn metadata_changed(&self, path: &Path) -> bool {
        [&self.git_dir, &self.common_dir]
            .into_iter()
            .any(|directory| {
                let Ok(relative) = path.strip_prefix(directory) else {
                    return false;
                };
                if relative
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().ends_with(b".lock"))
                {
                    return false;
                }
                relative.as_os_str().is_empty()
                    || relative.starts_with("refs")
                    || relative.starts_with("reftable")
                    || [
                        "HEAD",
                        "index",
                        "packed-refs",
                        "config",
                        "config.worktree",
                        "commondir",
                        "gitdir",
                        "shallow",
                        "info",
                        "info/exclude",
                    ]
                    .iter()
                    .any(|name| relative == Path::new(name))
            })
    }

    fn metadata_needs_full_sync(&self, path: &Path, topology: bool) -> bool {
        [&self.git_dir, &self.common_dir]
            .into_iter()
            .any(|directory| {
                let Ok(relative) = path.strip_prefix(directory) else {
                    return false;
                };
                if relative == Path::new("HEAD")
                    || relative == Path::new("packed-refs")
                    || relative == Path::new("shallow")
                {
                    return false;
                }
                if relative.starts_with("refs") || relative.starts_with("reftable") {
                    return topology;
                }
                true
            })
    }

    fn affects(&self, path: &Path) -> bool {
        if [&self.worktree, &self.git_dir, &self.common_dir]
            .into_iter()
            .any(|directory| directory.starts_with(path))
            || self.metadata_changed(path)
        {
            return true;
        }
        // Do not treat objects, logs, locks, or other worktrees' private metadata
        // as worktree edits even when the Git directory is inside the worktree.
        if path.starts_with(&self.git_dir) || path.starts_with(&self.common_dir) {
            return false;
        }
        let Ok(relative) = path.strip_prefix(&self.worktree) else {
            return false;
        };
        relative == Path::new(".git")
            || !relative.components().any(|part| part.as_os_str() == ".git")
    }
}

struct CachedRepoDirs {
    target: RepositoryWatchTarget,
    base_dirs: HashSet<PathBuf>,
    tracked_dirs: HashSet<PathBuf>,
}

fn collect_base_directories(target: &RepositoryWatchTarget) -> Result<HashSet<PathBuf>> {
    let mut directories = HashSet::new();
    // When a root disappears, creation events in its surviving ancestor let us
    // restore the watches. The degraded-mode rescan is a second recovery path.
    for root in [&target.worktree, &target.git_dir, &target.common_dir] {
        if let Some(parent) = root.ancestors().find(|path| path.is_dir()) {
            directories.insert(parent.to_path_buf());
        }
    }
    for root in [&target.git_dir, &target.common_dir] {
        ensure!(
            root.is_dir(),
            "Git directory unavailable: {}",
            root.display()
        );
        for name in ["refs", "info", "reftable"] {
            collect_metadata_directories(&root.join(name), &mut directories)?;
        }
    }
    ensure!(
        fs::symlink_metadata(&target.worktree)?.is_dir(),
        "Working tree unavailable: {}",
        target.worktree.display()
    );
    let git_dir = target.git_dir.clone();
    let common_dir = target.common_dir.clone();
    for entry in ignore::WalkBuilder::new(&target.worktree)
        .hidden(false)
        .ignore(false)
        .follow_links(false)
        .filter_entry(move |entry| {
            entry.file_type().is_some_and(|kind| kind.is_dir())
                && entry.file_name() != ".git"
                && !entry.path().starts_with(&git_dir)
                && !entry.path().starts_with(&common_dir)
        })
        .build()
    {
        let entry = entry?;
        directories.insert(entry.into_path());
    }
    Ok(directories)
}

fn collect_tracked_directories(
    target: &RepositoryWatchTarget,
    base_dirs: &HashSet<PathBuf>,
) -> Result<HashSet<PathBuf>> {
    // Ignored directories may still contain tracked files. Watch their parents
    // too, without walking ignored build outputs or following replaced symlinks.
    let mut tracked_directories = HashSet::new();
    for file in git::tracked_paths(&target.worktree)? {
        let absolute = target.worktree.join(file);
        for parent in absolute.parent().into_iter().flat_map(Path::ancestors) {
            if parent == target.worktree {
                break;
            }
            if !base_dirs.contains(parent) {
                tracked_directories.insert(parent.to_path_buf());
            }
        }
    }
    let mut tracked_directories = tracked_directories.into_iter().collect::<Vec<_>>();
    tracked_directories.sort(); // parents precede children
    let mut accepted = HashSet::new();
    for directory in tracked_directories {
        if directory
            .parent()
            .is_some_and(|parent| base_dirs.contains(parent) || accepted.contains(parent))
            && fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir())
        {
            accepted.insert(directory);
        }
    }
    Ok(accepted)
}

fn collect_metadata_directories(root: &Path, directories: &mut HashSet<PathBuf>) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        directories.insert(directory.clone());
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

fn watch_worker(
    requests: mpsc::Receiver<WatchCommand>,
    sender: async_channel::Sender<Message>,
    overflow: Arc<AtomicBool>,
    overflow_tx: async_channel::Sender<()>,
) {
    let mut watcher: Option<RecommendedWatcher> = None;
    let mut registered = HashMap::<PathBuf, DirIdentity>::new();
    let mut cached = HashMap::<PathBuf, CachedRepoDirs>::new();
    while let Ok(mut command) = requests.recv() {
        // If discovery was slow, use the latest set of owners without losing
        // invalidations or sync upgrades for directories that were modified.
        while let Ok(next) = requests.try_recv() {
            command.targets = next.targets;
            for (root, kind) in next.sync_roots {
                command
                    .sync_roots
                    .entry(root)
                    .and_modify(|existing| *existing = existing.merge(kind))
                    .or_insert(kind);
            }
            command.invalidated.extend(next.invalidated);
            command.reset |= next.reset;
        }
        let mut changed = command.reset;
        if command.reset {
            watcher = None;
            registered.clear();
            cached.clear();
        }
        let active_roots: HashSet<&Path> = command
            .targets
            .iter()
            .map(|target| target.worktree.as_path())
            .collect();
        cached.retain(|root, _| active_roots.contains(root.as_path()));

        let mut desired = HashSet::new();
        let mut status = Ok(());
        let mut synced_roots = Vec::new();
        for target in &command.targets {
            let sync_kind = command.sync_roots.get(&target.worktree).copied();
            let needs_full = sync_kind == Some(SyncKind::Full)
                || cached
                    .get(&target.worktree)
                    .is_none_or(|entry| entry.target != *target);
            if needs_full {
                synced_roots.push(target.worktree.clone());
                match collect_base_directories(target)
                    .and_then(|base_dirs| {
                        let tracked_dirs = collect_tracked_directories(target, &base_dirs)?;
                        Ok((base_dirs, tracked_dirs))
                    })
                    .with_context(|| format!("Cannot watch {}", target.worktree.display()))
                {
                    Ok((base_dirs, tracked_dirs)) => {
                        cached.insert(
                            target.worktree.clone(),
                            CachedRepoDirs {
                                target: target.clone(),
                                base_dirs,
                                tracked_dirs,
                            },
                        );
                    }
                    Err(error) => {
                        status = Err(format!("{error:#}"));
                    }
                }
            } else if sync_kind == Some(SyncKind::TrackedOnly)
                && let Some(entry) = cached.get_mut(&target.worktree)
            {
                synced_roots.push(target.worktree.clone());
                match collect_tracked_directories(target, &entry.base_dirs)
                    .with_context(|| format!("Cannot watch {}", target.worktree.display()))
                {
                    Ok(tracked_dirs) => entry.tracked_dirs = tracked_dirs,
                    Err(error) => status = Err(format!("{error:#}")),
                }
            }
            if let Some(entry) = cached.get(&target.worktree) {
                desired.extend(entry.base_dirs.iter().cloned());
                desired.extend(entry.tracked_dirs.iter().cloned());
            }
        }
        if desired.is_empty() {
            watcher = None;
            registered.clear();
        } else {
            if watcher.is_none() {
                let events = sender.clone();
                let overflow = overflow.clone();
                let overflow_tx = overflow_tx.clone();
                match notify::recommended_watcher(move |event: notify::Result<Event>| {
                    if event.as_ref().is_ok_and(|event| {
                        !event.need_rescan() && matches!(event.kind, EventKind::Access(_))
                    }) {
                        return;
                    }
                    if events.try_send(Message::Event(event)).is_err() {
                        overflow.store(true, Ordering::Release);
                        let _ = overflow_tx.try_send(());
                    }
                }) {
                    Ok(created) => {
                        watcher = Some(created);
                        changed = true;
                    }
                    Err(error) => status = Err(error.to_string()),
                }
            }
            if let Some(watcher) = &mut watcher {
                let stale = registered
                    .iter()
                    .filter(|(path, id)| {
                        !desired.contains(*path)
                            || command
                                .invalidated
                                .iter()
                                .any(|removed| path.starts_with(removed))
                            || dir_identity(path).ok().as_ref() != Some(*id)
                    })
                    .map(|(path, _)| path.clone())
                    .collect::<Vec<_>>();
                for path in stale {
                    let _ = watcher.unwatch(&path);
                    registered.remove(&path);
                    changed = true;
                }
                for directory in desired
                    .iter()
                    .filter(|path| !registered.contains_key(*path))
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    let before = dir_identity(&directory);
                    match watcher.watch(&directory, RecursiveMode::NonRecursive) {
                        Ok(()) => {
                            let after = dir_identity(&directory);
                            match (before, after) {
                                (Ok(a), Ok(b)) if a == b => {
                                    registered.insert(directory, b);
                                    changed = true;
                                }
                                _ => {
                                    let _ = watcher.unwatch(&directory);
                                    status = Err(format!(
                                        "{}: directory changed during watch registration",
                                        directory.display()
                                    ));
                                }
                            }
                        }
                        Err(error) => {
                            status = Err(format!("{}: {error}", directory.display()));
                        }
                    }
                }
            }
        }
        if sender
            .send_blocking(Message::Registered {
                status,
                changed,
                synced_roots,
            })
            .is_err()
        {
            break;
        }
    }
}
