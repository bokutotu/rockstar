//! Tree snapshots and tree-specific change filtering. OS watches live in `fs_watch`.
use anyhow::{Context as _, Result};
use notify::{Event, EventKind, event::ModifyKind};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

const MAX_ENTRIES: usize = 50_000;

pub(super) struct TreeSnapshot {
    pub paths: Vec<String>,
    pub watch_directories: HashSet<PathBuf>,
    pub git: super::git_status::GitStatus,
}

impl TreeSnapshot {
    // Add only indexed paths, without walking untracked siblings in hidden directories.
    fn add_tracked_hidden(&mut self, root: &Path, paths: Vec<PathBuf>) {
        let mut missing_parents = HashSet::new();
        for path in paths {
            let parents: Vec<_> = path
                .ancestors()
                .skip(1)
                .map(|dir| (dir, root.join(dir)))
                .take_while(|(_, dir)| !self.watch_directories.contains(dir))
                .collect();
            if self.paths.len() + parents.len() >= MAX_ENTRIES {
                break;
            }
            // Match the walker's no-follow policy if a directory was replaced by a link.
            if parents.iter().rev().any(|(_, dir)| dir.is_symlink()) {
                continue;
            }
            let file = root.join(&path);
            if !file.symlink_metadata().is_ok_and(|meta| !meta.is_dir()) {
                // A deleted file can reappear without an index change.
                if let Some((_, parent)) = parents.first() {
                    missing_parents.insert(parent.clone());
                }
                continue;
            }
            for (relative, dir) in parents {
                self.watch_directories.insert(dir);
                self.paths.push(format!("{}/", relative.to_string_lossy()));
            }
            self.paths.push(path.to_string_lossy().into_owned());
        }
        self.watch_directories.extend(missing_parents);
    }
}

pub(super) fn scan_tree(root: &Path) -> Result<TreeSnapshot> {
    let mut snapshot = TreeSnapshot {
        paths: Vec::new(),
        git: Default::default(),
        // The parent covers removal/replacement of the root. FsWatch resolves
        // missing directories to their nearest surviving ancestor.
        watch_directories: HashSet::from([root.parent().unwrap_or(root).to_path_buf()]),
    };
    match fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(snapshot),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(snapshot),
        Err(error) => return Err(error).with_context(|| format!("Cannot scan {}", root.display())),
    }
    for entry in ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| {
            entry.depth() == 0 || !entry.file_name().as_encoded_bytes().starts_with(b".")
        })
        .build()
    {
        let entry = entry.with_context(|| format!("Cannot scan {}", root.display()))?;
        let directory = entry.file_type().is_some_and(|kind| kind.is_dir());
        if directory {
            snapshot
                .watch_directories
                .insert(entry.path().to_path_buf());
        }
        if entry.depth() == 0 {
            continue;
        }
        let relative = entry.path().strip_prefix(root)?;
        let mut path = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if directory {
            path.push('/');
        }
        snapshot.paths.push(path);
        if snapshot.paths.len() >= MAX_ENTRIES {
            break;
        }
    }
    match super::git_status::load(root) {
        Ok((git, hidden)) => {
            snapshot.add_tracked_hidden(root, hidden);
            snapshot
                .watch_directories
                .extend(git.watch_directories.iter().cloned());
            snapshot.git = git;
        }
        Err(error) => snapshot.git.error = Some(format!("Git status: {error:#}")),
    }
    // Lexicographic component ordering, folders before files at each depth.
    snapshot.paths.sort_by_cached_key(|path| {
        let pieces = path.trim_end_matches('/').split('/').collect::<Vec<_>>();
        pieces
            .iter()
            .enumerate()
            .map(|(i, part)| {
                (
                    i + 1 == pieces.len() && !path.ends_with('/'),
                    part.to_string(),
                )
            })
            .collect::<Vec<_>>()
    });
    Ok(snapshot)
}

pub(super) fn affects_tree(root: &Path, event: &Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    let topology = matches!(
        event.kind,
        EventKind::Any
            | EventKind::Other
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(ModifyKind::Name(_) | ModifyKind::Any | ModifyKind::Other)
    );
    event.paths.iter().any(|path| {
        if topology && root.starts_with(path) {
            return true;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        // Even untracked ignore files affect visibility. GitStatus::affects covers tracked dot paths.
        let ignore_file = relative
            .file_name()
            .is_some_and(|name| name == ".gitignore" || name == ".ignore");
        let visible = if ignore_file {
            relative.parent().unwrap_or(Path::new(""))
        } else {
            relative
        };
        (topology || ignore_file)
            && !visible
                .components()
                .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
    })
}
