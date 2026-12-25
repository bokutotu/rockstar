//! Git decorations are computed off the UI thread, relative to the tree root.
use crate::git_cmd;
use anyhow::{Context as _, Result, ensure};
use notify::{Event, EventKind};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Changes {
    pub branch: bool,
    pub uncommitted: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct GitStatus {
    pub paths: HashMap<String, Changes>,
    pub base: Option<String>,
    pub watch_directories: HashSet<PathBuf>,
    pub error: Option<String>,
}

impl GitStatus {
    pub(super) fn affects(&self, root: &Path, event: &Event) -> bool {
        !matches!(event.kind, EventKind::Access(_))
            && (event.need_rescan()
                || event.paths.is_empty()
                || event.paths.iter().any(|path| {
                    path.starts_with(root)
                        || self
                            .watch_directories
                            .iter()
                            .any(|dir| path.starts_with(dir))
                }))
    }

    fn mark(&mut self, root: &Path, repository: &Path, path: PathBuf, branch: bool) {
        let absolute = repository.join(path);
        let Ok(relative) = absolute.strip_prefix(root) else {
            return;
        };
        let path = relative.to_string_lossy().into_owned();
        // Aggregate both flags independently so a folder may contain both kinds.
        for end in path
            .match_indices('/')
            .map(|(i, _)| i + 1)
            .chain(std::iter::once(path.len()))
        {
            let status = self.paths.entry(path[..end].to_owned()).or_default();
            if branch {
                status.branch = true;
            } else {
                status.uncommitted = true;
            }
        }
    }
}

fn checked(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    git_cmd::checked(git_cmd::git(root).args(args))
}

fn nul_paths(data: &[u8]) -> impl Iterator<Item = PathBuf> + '_ {
    data.split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(git_cmd::bytes_to_path)
}

fn status_paths(data: &[u8]) -> Result<Vec<PathBuf>> {
    let mut fields = data
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    let mut paths = Vec::new();
    while let Some(record) = fields.next() {
        ensure!(
            record.len() > 3 && record[2] == b' ',
            "Invalid git status record"
        );
        paths.push(git_cmd::bytes_to_path(&record[3..]));
        if record[..2]
            .iter()
            .any(|status| matches!(status, b'R' | b'C'))
        {
            let source = fields.next().context("Missing git rename source")?;
            paths.push(git_cmd::bytes_to_path(source));
        }
    }
    Ok(paths)
}

pub(super) fn load(root: &Path) -> Result<(GitStatus, Vec<PathBuf>)> {
    let Some(repo) = git_cmd::resolve_repo_paths(root, true)? else {
        return Ok(Default::default());
    };
    // Use fixed globs relative to the tree root for dotfiles and files inside dot directories.
    let hidden = checked(
        root,
        &[
            "--no-literal-pathspecs",
            "ls-files",
            "--cached",
            "--deduplicate",
            "-z",
            "--",
            ":(glob)**/.*",
            ":(glob)**/.*/**",
        ],
    )?;
    let hidden = nul_paths(&hidden).collect();
    let mut status = GitStatus {
        watch_directories: git_cmd::collect_git_watch_dirs(&repo),
        ..Default::default()
    };
    let repository = repo.worktree;
    let data = checked(
        &repository,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    for path in status_paths(&data)? {
        status.mark(root, &repository, path, false);
    }
    if !repo.has_head {
        return Ok((status, hidden)); // A new repository still has staged/untracked decorations.
    }
    match git_cmd::resolve_base_branch(&repository) {
        git_cmd::BaseBranchResolution::Resolved(base) => {
            let data = checked(
                &repository,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    &base.merge_base,
                    "HEAD",
                    "--",
                ],
            )?;
            for path in nul_paths(&data) {
                status.mark(root, &repository, path, true);
            }
            status.base = Some(base.name);
        }
        git_cmd::BaseBranchResolution::UnresolvedConfigured(base) => {
            status.error = Some(format!("Cannot resolve base branch: {base}"));
        }
        git_cmd::BaseBranchResolution::None => {}
    }
    Ok((status, hidden))
}
