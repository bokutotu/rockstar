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

fn watch_refs(directory: PathBuf, targets: &mut HashSet<PathBuf>) {
    if !targets.insert(directory.clone()) {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                watch_refs(entry.path(), targets);
            }
        }
    }
}

const DEFAULT_BASE_REFS: &[&str] = &[
    "refs/remotes/origin/HEAD",
    "refs/remotes/upstream/HEAD",
    "refs/heads/main",
    "refs/heads/master",
    "refs/heads/trunk",
    "refs/remotes/origin/main",
    "refs/remotes/origin/master",
];

fn default_base_candidates(repository: &Path) -> Vec<(String, String)> {
    let Ok(data) = checked(
        repository,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(symref)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
            "refs/remotes/origin/HEAD",
            "refs/remotes/upstream/HEAD",
            "refs/heads/main",
            "refs/heads/master",
            "refs/heads/trunk",
            "refs/remotes/origin/main",
            "refs/remotes/origin/master",
        ],
    ) else {
        return Vec::new();
    };
    let mut found: HashMap<&str, (&str, &str)> = HashMap::new();
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let mut fields = line.split('\0');
        let (Some(refname), Some(symref), Some(obj_type), Some(obj_oid), Some(peeled_type), Some(peeled_oid)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };
        let commit_oid = if obj_type == "commit" && !obj_oid.is_empty() {
            obj_oid
        } else if peeled_type == "commit" && !peeled_oid.is_empty() {
            peeled_oid
        } else {
            continue;
        };
        found.insert(refname, (symref, commit_oid));
    }
    let mut candidates = Vec::new();
    for &refname in DEFAULT_BASE_REFS {
        let Some(&(symref, oid)) = found.get(refname) else {
            continue;
        };
        let is_remote_head = matches!(
            refname,
            "refs/remotes/origin/HEAD" | "refs/remotes/upstream/HEAD"
        );
        if is_remote_head && symref.is_empty() {
            continue;
        }
        let display_ref = if !symref.is_empty() { symref } else { refname };
        candidates.push((display_ref.to_owned(), oid.to_owned()));
    }
    candidates
}

fn display_base_name(reference: &str) -> String {
    reference
        .strip_prefix("refs/heads/")
        .or_else(|| reference.strip_prefix("refs/remotes/"))
        .unwrap_or(reference)
        .to_owned()
}

pub(super) fn load(root: &Path) -> Result<GitStatus> {
    let Some(repo) = git_cmd::resolve_repo_paths(root, true)? else {
        return Ok(GitStatus::default());
    };
    let repository = repo.worktree;
    let mut status = GitStatus::default();
    for dir in [repo.git_dir, repo.common_dir] {
        status.watch_directories.insert(dir.clone());
        watch_refs(dir.join("refs"), &mut status.watch_directories);
    }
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
        return Ok(status); // A new repository still has staged/untracked decorations.
    }
    let configured = git_cmd::optional(&repository, &["config", "--get", "rockstar.baseBranch"]);
    let candidates: Vec<(String, String)> = if let Some(base) = configured.as_ref() {
        git_cmd::optional(
            &repository,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{base}^{{commit}}"),
            ],
        )
        .into_iter()
        .map(|oid| (base.clone(), oid))
        .collect()
    } else {
        default_base_candidates(&repository)
    };
    for (base, oid) in candidates {
        let Some(merge_base) = git_cmd::optional(&repository, &["merge-base", "HEAD", &oid]) else {
            continue;
        };
        let data = checked(
            &repository,
            &[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                &merge_base,
                "HEAD",
                "--",
            ],
        )?;
        for path in nul_paths(&data) {
            status.mark(root, &repository, path, true);
        }
        status.base = Some(display_base_name(&base));
        return Ok(status);
    }
    if let Some(base) = configured {
        status.error = Some(format!("Cannot resolve base branch: {base}"));
    }
    Ok(status)
}
