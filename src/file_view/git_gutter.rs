//! Per-line Git change tracking for `FileView` (committed branch changes + uncommitted edits).
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use gpui_kit::{AppContext as _, Context, Task, Window};
use notify::{Event, EventKind};
use similar::{DiffTag, TextDiff};

use super::FileView;
use crate::{
    fs_watch::{FsWatch, WatchTargets, WatchUpdate},
    git_cmd,
};

const MAX_DIFF_BYTES: u64 = 16 * 1024 * 1024;
const DIFF_TIMEOUT: Duration = Duration::from_millis(500);
const SYNC_DIFF_LIMIT: usize = 64 * 1024;
const GIT_WATCH_DEBOUNCE: Duration = Duration::from_millis(100);
const LARGE_DIFF_DEBOUNCE: Duration = Duration::from_millis(60);

#[derive(Default)]
pub(super) struct GitGutterState {
    baseline: GitFileBaseline,
    watch: Option<FsWatch>,
    refresh: Option<Task<()>>,
    refresh_pending: bool,
    debounce: Option<Task<()>>,
    diff_task: Option<Task<()>>,
    diff_generation: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineGitChange {
    pub branch: bool,
    pub uncommitted: bool,
    pub branch_deleted_above: bool,
    pub branch_deleted_below: bool,
    pub uncommitted_deleted_above: bool,
    pub uncommitted_deleted_below: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GitFileBaseline {
    pub tracked_or_unignored: bool,
    pub head_text: Option<String>,
    pub head_branch_lines: Vec<bool>,
    pub head_branch_deletions: Vec<usize>,
    pub watch_directories: HashSet<PathBuf>,
}

impl GitFileBaseline {
    pub(crate) fn affects(&self, event: &Event) -> bool {
        if matches!(event.kind, EventKind::Access(_)) {
            return false;
        }
        if event.need_rescan() || event.paths.is_empty() {
            return !self.watch_directories.is_empty();
        }
        event.paths.iter().any(|path| {
            if path
                .file_name()
                .is_some_and(|name| name.as_encoded_bytes().ends_with(b".lock"))
            {
                return false;
            }
            self.watch_directories
                .iter()
                .any(|dir| path.starts_with(dir))
        })
    }
}

enum TreeBlob {
    Missing,
    Text(String),
    NonText,
}

fn normalize_text(raw: &str) -> String {
    raw.strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
}

fn read_tree_blob(root: &Path, revision: &str, rel_path: &Path) -> TreeBlob {
    let Ok(data) = git_cmd::checked(
        git_cmd::git(root)
            .args(["ls-tree", "-l", "-z", revision, "--"])
            .arg(rel_path),
    ) else {
        return TreeBlob::NonText;
    };
    if data.is_empty() {
        return TreeBlob::Missing;
    }
    let record = data.split(|&b| b == 0).next().unwrap_or(&[]);
    let Some(tab) = record.iter().position(|&b| b == b'\t') else {
        return TreeBlob::NonText;
    };
    let Ok(meta) = std::str::from_utf8(&record[..tab]) else {
        return TreeBlob::NonText;
    };
    let mut fields = meta.split_whitespace();
    let (Some(mode), Some(kind), Some(oid), Some(size_str)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return TreeBlob::NonText;
    };
    if kind != "blob" || (mode != "100644" && mode != "100755") {
        return TreeBlob::NonText;
    }
    let Ok(size) = size_str.parse::<u64>() else {
        return TreeBlob::NonText;
    };
    if size > MAX_DIFF_BYTES {
        return TreeBlob::NonText;
    }
    let Ok(bytes) = git_cmd::checked(git_cmd::git(root).args(["cat-file", "blob", oid])) else {
        return TreeBlob::NonText;
    };
    if bytes.contains(&0) {
        return TreeBlob::NonText;
    }
    match String::from_utf8(bytes) {
        Ok(raw) => TreeBlob::Text(normalize_text(&raw)),
        Err(_) => TreeBlob::NonText,
    }
}

fn is_ignored(root: &Path, rel_path: &Path) -> bool {
    git_cmd::git(root)
        .args(["check-ignore", "-q", "--"])
        .arg(rel_path)
        .status()
        .is_ok_and(|s| s.success())
}

fn diff_line_count(text: &str) -> usize {
    text.split_inclusive('\n').count()
}

fn diff_base_to_head(base: Option<&str>, head: &str) -> (Vec<bool>, Vec<usize>) {
    let head_lines = diff_line_count(head);
    let Some(base) = base else {
        return (vec![true; head_lines], Vec::new());
    };
    if base == head {
        return (vec![false; head_lines], Vec::new());
    }
    let mut branch = vec![false; head_lines];
    let mut deletions = Vec::new();
    let diff = TextDiff::configure()
        .timeout(DIFF_TIMEOUT)
        .diff_lines(base, head);
    for op in diff.ops() {
        match op.tag() {
            DiffTag::Equal => {}
            DiffTag::Insert | DiffTag::Replace => {
                for line in op.new_range() {
                    if let Some(slot) = branch.get_mut(line) {
                        *slot = true;
                    }
                }
            }
            DiffTag::Delete => {
                deletions.push(op.new_range().start);
            }
        }
    }
    (branch, deletions)
}

/// Load repository baseline (`HEAD` text + committed branch changes vs merge-base) off the UI thread.
pub(crate) fn load_baseline(path: &Path) -> GitFileBaseline {
    let Some(parent) = path.parent().filter(|p| p.is_dir()) else {
        return GitFileBaseline::default();
    };
    let Ok(Some(repo)) = git_cmd::resolve_repo_paths(parent, true) else {
        return GitFileBaseline::default();
    };
    let watch_directories = git_cmd::collect_git_watch_dirs(&repo);
    let worktree = repo
        .worktree
        .canonicalize()
        .unwrap_or_else(|_| repo.worktree.clone());
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let Ok(rel_path) = canonical_path.strip_prefix(&worktree) else {
        return GitFileBaseline {
            watch_directories,
            ..Default::default()
        };
    };

    if !repo.has_head {
        return GitFileBaseline {
            tracked_or_unignored: !is_ignored(&worktree, rel_path),
            head_text: None,
            head_branch_lines: Vec::new(),
            head_branch_deletions: Vec::new(),
            watch_directories,
        };
    }

    let head_text = match read_tree_blob(&worktree, "HEAD", rel_path) {
        TreeBlob::Text(text) => text,
        TreeBlob::Missing => {
            return GitFileBaseline {
                tracked_or_unignored: !is_ignored(&worktree, rel_path),
                head_text: None,
                head_branch_lines: Vec::new(),
                head_branch_deletions: Vec::new(),
                watch_directories,
            };
        }
        TreeBlob::NonText => {
            return GitFileBaseline {
                watch_directories,
                ..Default::default()
            };
        }
    };

    let (head_branch_lines, head_branch_deletions) =
        match git_cmd::resolve_base_branch(&worktree) {
            git_cmd::BaseBranchResolution::Resolved(base) => {
                if repo.head_oid.as_deref() == Some(base.merge_base.as_str()) {
                    (vec![false; diff_line_count(&head_text)], Vec::new())
                } else {
                    match read_tree_blob(&worktree, &base.merge_base, rel_path) {
                        TreeBlob::Text(base_text) => {
                            diff_base_to_head(Some(&base_text), &head_text)
                        }
                        TreeBlob::Missing => diff_base_to_head(None, &head_text),
                        TreeBlob::NonText => (vec![false; diff_line_count(&head_text)], Vec::new()),
                    }
                }
            }
            git_cmd::BaseBranchResolution::UnresolvedConfigured(_)
            | git_cmd::BaseBranchResolution::None => {
                (vec![false; diff_line_count(&head_text)], Vec::new())
            }
        };

    GitFileBaseline {
        tracked_or_unignored: true,
        head_text: Some(head_text),
        head_branch_lines,
        head_branch_deletions,
        watch_directories,
    }
}

fn mark_deletion(changes: &mut [LineGitChange], boundary: usize, branch: bool, uncommitted: bool) {
    if changes.is_empty() || (!branch && !uncommitted) {
        return;
    }
    if boundary < changes.len() {
        if branch {
            changes[boundary].branch_deleted_above = true;
        }
        if uncommitted {
            changes[boundary].uncommitted_deleted_above = true;
        }
    } else {
        let last = changes.len() - 1;
        if branch {
            changes[last].branch_deleted_below = true;
        }
        if uncommitted {
            changes[last].uncommitted_deleted_below = true;
        }
    }
}

/// Compute per-line branch and uncommitted change flags for `current_text` against `baseline`.
pub(crate) fn compute_line_changes(
    baseline: &GitFileBaseline,
    current_text: &str,
) -> Vec<LineGitChange> {
    if !baseline.tracked_or_unignored {
        return Vec::new();
    }
    let new_lines = diff_line_count(current_text);
    let Some(head_text) = baseline.head_text.as_deref() else {
        return vec![
            LineGitChange {
                uncommitted: true,
                ..Default::default()
            };
            new_lines
        ];
    };

    if head_text == current_text {
        let mut changes = vec![LineGitChange::default(); new_lines.max(1)];
        for (i, &branch) in baseline.head_branch_lines.iter().enumerate() {
            if let Some(slot) = changes.get_mut(i) {
                slot.branch = branch;
            }
        }
        for &del in &baseline.head_branch_deletions {
            mark_deletion(&mut changes, del, true, false);
        }
        return changes;
    }

    let mut changes = vec![LineGitChange::default(); new_lines.max(1)];
    let diff = TextDiff::configure()
        .timeout(DIFF_TIMEOUT)
        .diff_lines(head_text, current_text);
    let ops = diff.ops();

    for op in ops {
        let old = op.old_range();
        let new = op.new_range();
        match op.tag() {
            DiffTag::Equal => {
                for (o, n) in old.zip(new) {
                    if baseline.head_branch_lines.get(o).copied().unwrap_or(false)
                        && let Some(slot) = changes.get_mut(n)
                    {
                        slot.branch = true;
                    }
                }
            }
            DiffTag::Insert => {
                for n in new {
                    if let Some(slot) = changes.get_mut(n) {
                        slot.uncommitted = true;
                    }
                }
            }
            DiffTag::Replace => {
                let old_len = old.len();
                let new_len = new.len();
                for (k, n) in new.enumerate() {
                    let Some(slot) = changes.get_mut(n) else {
                        continue;
                    };
                    slot.uncommitted = true;
                    if old_len == 0 {
                        continue;
                    }
                    let had_branch = if old_len == new_len {
                        baseline
                            .head_branch_lines
                            .get(old.start + k)
                            .copied()
                            .unwrap_or(false)
                    } else if new_len > old_len {
                        let o = old.start + (k * old_len) / new_len;
                        baseline.head_branch_lines.get(o).copied().unwrap_or(false)
                    } else {
                        let o_start = old.start + (k * old_len) / new_len;
                        let o_end =
                            (old.start + ((k + 1) * old_len).div_ceil(new_len)).min(old.end);
                        (o_start..o_end)
                            .any(|o| baseline.head_branch_lines.get(o).copied().unwrap_or(false))
                    };
                    slot.branch = had_branch;
                }
            }
            DiffTag::Delete => {
                let had_branch = old
                    .into_iter()
                    .any(|o| baseline.head_branch_lines.get(o).copied().unwrap_or(false));
                mark_deletion(&mut changes, new.start, had_branch, true);
            }
        }
    }

    // Project committed branch deletions through the HEAD -> current mapping.
    let mut op_idx = 0usize;
    for &del in &baseline.head_branch_deletions {
        while op_idx < ops.len() && ops[op_idx].old_range().end < del {
            op_idx += 1;
        }
        let mapped = if let Some(op) = ops.get(op_idx) {
            let old = op.old_range();
            let new = op.new_range();
            match op.tag() {
                DiffTag::Equal => new.start + del.saturating_sub(old.start),
                _ => new.start,
            }
        } else {
            new_lines
        };
        mark_deletion(&mut changes, mapped, true, false);
    }

    changes
}

impl FileView {
    pub(super) fn refresh_git_baseline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.buffer.read(cx).path.clone();
        if path.parent().is_none_or(|parent| !parent.is_dir()) {
            return;
        }
        self.git_gutter.refresh_pending = true;
        if self.git_gutter.refresh.is_some() {
            return;
        }
        self.git_gutter.refresh_pending = false;
        self.git_gutter.debounce = None;
        let load = cx.background_spawn(async move { load_baseline(&path) });
        self.git_gutter.refresh = Some(cx.spawn_in(window, async move |this, cx| {
            let baseline = load.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_gutter.refresh = None;
                this.apply_git_baseline(baseline, window, cx);
                if this.git_gutter.refresh_pending {
                    this.request_git_refresh(window, cx);
                }
            });
        }));
    }

    pub(super) fn recheck_git_baseline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(watch) = &self.git_gutter.watch {
            watch.recheck();
        }
        self.refresh_git_baseline(window, cx);
    }

    fn request_git_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.git_gutter.refresh_pending = true;
        if self.git_gutter.refresh.is_some() || self.git_gutter.debounce.is_some() {
            return;
        }
        self.git_gutter.debounce = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(GIT_WATCH_DEBOUNCE).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.git_gutter.debounce = None;
                this.refresh_git_baseline(window, cx);
            });
        }));
    }

    fn handle_git_watch_update(
        &mut self,
        update: WatchUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match update {
            WatchUpdate::Changed(event) => {
                if self.git_gutter.baseline.affects(&event) {
                    self.request_git_refresh(window, cx);
                }
            }
            WatchUpdate::Rescan => self.request_git_refresh(window, cx),
            WatchUpdate::Error(_) => {}
        }
    }

    fn apply_git_baseline(
        &mut self,
        baseline: GitFileBaseline,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !baseline.watch_directories.is_empty() {
            if self.git_gutter.watch.is_none() {
                let (watch, receiver) = FsWatch::new();
                cx.spawn_in(window, async move |this, cx| {
                    while let Ok(update) = receiver.recv().await {
                        if this
                            .update_in(cx, |this, window, cx| {
                                this.handle_git_watch_update(update, window, cx);
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
                self.git_gutter.watch = Some(watch);
            }
            if let Some(watch) = &self.git_gutter.watch {
                watch.set_targets(WatchTargets {
                    directories: baseline.watch_directories.clone(),
                });
            }
        } else if let Some(watch) = &self.git_gutter.watch {
            watch.set_targets(WatchTargets {
                directories: HashSet::new(),
            });
        }

        if self.git_gutter.baseline != baseline {
            self.git_gutter.baseline = baseline;
            self.update_git_gutter(window, cx);
        }
    }

    pub(super) fn update_git_gutter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.git_gutter.baseline.tracked_or_unignored {
            self.git_gutter.diff_task = None;
            if !self.surface.git_changes.is_empty() {
                self.surface.git_changes.clear();
                cx.notify();
            }
            return;
        }

        let (version, text_len, fast_path) = {
            let buf = self.buffer.read(cx);
            let fast = buf.text.len() <= SYNC_DIFF_LIMIT
                || self.git_gutter.baseline.head_text.is_none()
                || self.git_gutter.baseline.head_text.as_deref() == Some(buf.text.as_str());
            (buf.version, buf.text.len(), fast)
        };

        if fast_path {
            self.git_gutter.diff_task = None;
            let next = {
                let buf = self.buffer.read(cx);
                compute_line_changes(&self.git_gutter.baseline, &buf.text)
            };
            if self.surface.git_changes != next {
                self.surface.git_changes = next;
                cx.notify();
            }
            return;
        }

        let _ = text_len;
        self.git_gutter.diff_generation = self.git_gutter.diff_generation.wrapping_add(1);
        let generation = self.git_gutter.diff_generation;
        let baseline = self.git_gutter.baseline.clone();
        let text = self.buffer.read(cx).text.clone();
        let bg = cx.background_executor().clone();
        self.git_gutter.diff_task = Some(cx.spawn_in(window, async move |this, cx| {
            bg.timer(LARGE_DIFF_DEBOUNCE).await;
            let still_current = this
                .read_with(cx, |this, cx| {
                    this.git_gutter.diff_generation == generation
                        && this.buffer.read(cx).version == version
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let next = bg
                .spawn(async move { compute_line_changes(&baseline, &text) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.git_gutter.diff_generation == generation
                    && this.buffer.read(cx).version == version
                    && this.surface.git_changes != next
                {
                    this.surface.git_changes = next;
                    cx.notify();
                }
            });
        }));
    }
}
