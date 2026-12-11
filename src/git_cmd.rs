//! Shared non-interactive Git subprocess construction and repository discovery.
use anyhow::{Context as _, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    os::unix::ffi::OsStringExt as _,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

pub(crate) struct RepoPaths {
    pub worktree: PathBuf,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub has_head: bool,
    pub head_oid: Option<String>,
}

pub(crate) struct BaseBranch {
    pub name: String,
    pub merge_base: String,
}

pub(crate) enum BaseBranchResolution {
    Resolved(BaseBranch),
    UnresolvedConfigured(String),
    None,
}

pub(crate) fn git(root: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .args(["--no-pager", "--literal-pathspecs", "-c", "color.ui=false"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .stdin(Stdio::null());
    // A workspace always addresses its own worktree, not an inherited Git
    // command's alternate index or repository.
    for name in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        command.env_remove(name);
    }
    command
}

pub(crate) fn checked(command: &mut Command) -> Result<Vec<u8>> {
    let name = command.get_program().to_string_lossy().into_owned();
    let output = command
        .output()
        .with_context(|| format!("Could not run {name}"))?;
    ensure_success(&name, output)
}

pub(crate) fn ensure_success(name: &str, output: Output) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

pub(crate) fn optional(root: &Path, args: &[&str]) -> Option<String> {
    let output = git(root).args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(crate) fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

fn strip_trailing_newline(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

/// Resolve worktree, private git-dir, common git-dir, and (optionally) whether
/// `HEAD` points to a commit in a single `git rev-parse` invocation. Falls back
/// to separate queries if an embedded newline makes line splitting ambiguous.
/// Returns `Ok(None)` when `directory` is not inside a Git working tree.
pub(crate) fn resolve_repo_paths(directory: &Path, check_head: bool) -> Result<Option<RepoPaths>> {
    let mut command = git(directory);
    command.args([
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-dir",
        "--git-common-dir",
    ]);
    if check_head {
        command.args(["--verify", "--quiet", "HEAD"]);
    }
    let output = command.output().context("Could not run git")?;
    let trimmed = strip_trailing_newline(&output.stdout);
    if trimmed.is_empty() && !output.status.success() {
        return Ok(None);
    }
    let lines: Vec<&[u8]> = trimmed.split(|&b| b == b'\n').collect();
    if check_head {
        if output.status.success() && lines.len() == 4 {
            let head_oid = std::str::from_utf8(lines[3])
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            return Ok(Some(RepoPaths {
                worktree: bytes_to_path(lines[0]),
                git_dir: bytes_to_path(lines[1]),
                common_dir: bytes_to_path(lines[2]),
                has_head: true,
                head_oid,
            }));
        }
        // Unborn HEAD: Git prints the 3 paths and exits with status 1 and empty stderr.
        if !output.status.success() && output.stderr.is_empty() && lines.len() == 3 {
            return Ok(Some(RepoPaths {
                worktree: bytes_to_path(lines[0]),
                git_dir: bytes_to_path(lines[1]),
                common_dir: bytes_to_path(lines[2]),
                has_head: false,
                head_oid: None,
            }));
        }
    } else if output.status.success() && lines.len() == 3 {
        return Ok(Some(RepoPaths {
            worktree: bytes_to_path(lines[0]),
            git_dir: bytes_to_path(lines[1]),
            common_dir: bytes_to_path(lines[2]),
            has_head: false,
            head_oid: None,
        }));
    }

    // Fallback for paths containing embedded newlines or unexpected status.
    let toplevel = git(directory)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("Could not run git")?;
    if !toplevel.status.success() {
        return Ok(None);
    }
    let worktree = bytes_to_path(strip_trailing_newline(&toplevel.stdout));
    let git_dir_bytes = checked(git(directory).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
    ]))?;
    let common_dir_bytes = checked(git(directory).args([
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ]))?;
    let head_oid = check_head
        .then(|| optional(&worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]))
        .flatten();
    let has_head = head_oid.is_some();
    Ok(Some(RepoPaths {
        worktree,
        git_dir: bytes_to_path(strip_trailing_newline(&git_dir_bytes)),
        common_dir: bytes_to_path(strip_trailing_newline(&common_dir_bytes)),
        has_head,
        head_oid,
    }))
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
    let Ok(data) = checked(git(repository).args([
        "for-each-ref",
        "--format=%(refname)%00%(symref)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
        "refs/remotes/origin/HEAD",
        "refs/remotes/upstream/HEAD",
        "refs/heads/main",
        "refs/heads/master",
        "refs/heads/trunk",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ])) else {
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
        let (
            Some(refname),
            Some(symref),
            Some(obj_type),
            Some(obj_oid),
            Some(peeled_type),
            Some(peeled_oid),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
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

pub(crate) fn resolve_base_branch(repository: &Path) -> BaseBranchResolution {
    let configured = optional(repository, &["config", "--get", "rockstar.baseBranch"]);
    let candidates: Vec<(String, String)> = if let Some(base) = configured.as_ref() {
        optional(
            repository,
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
        default_base_candidates(repository)
    };
    for (base, oid) in candidates {
        let Some(merge_base) = optional(repository, &["merge-base", "HEAD", &oid]) else {
            continue;
        };
        return BaseBranchResolution::Resolved(BaseBranch {
            name: display_base_name(&base),
            merge_base,
        });
    }
    match configured {
        Some(base) => BaseBranchResolution::UnresolvedConfigured(base),
        None => BaseBranchResolution::None,
    }
}

fn collect_subdir_tree(directory: PathBuf, targets: &mut HashSet<PathBuf>) {
    if !targets.insert(directory.clone()) {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                collect_subdir_tree(entry.path(), targets);
            }
        }
    }
}

pub(crate) fn collect_git_watch_dirs(repo: &RepoPaths) -> HashSet<PathBuf> {
    let mut dirs = HashSet::new();
    for dir in [&repo.git_dir, &repo.common_dir] {
        dirs.insert(dir.clone());
        collect_subdir_tree(dir.join("refs"), &mut dirs);
        let reftable = dir.join("reftable");
        if reftable.is_dir() {
            collect_subdir_tree(reftable, &mut dirs);
        }
    }
    dirs
}
