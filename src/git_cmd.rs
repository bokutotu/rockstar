//! Shared non-interactive Git subprocess construction and repository discovery.
use anyhow::{Context as _, Result, ensure};
use std::{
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
            return Ok(Some(RepoPaths {
                worktree: bytes_to_path(lines[0]),
                git_dir: bytes_to_path(lines[1]),
                common_dir: bytes_to_path(lines[2]),
                has_head: true,
            }));
        }
        // Unborn HEAD: Git prints the 3 paths and exits with status 1 and empty stderr.
        if !output.status.success() && output.stderr.is_empty() && lines.len() == 3 {
            return Ok(Some(RepoPaths {
                worktree: bytes_to_path(lines[0]),
                git_dir: bytes_to_path(lines[1]),
                common_dir: bytes_to_path(lines[2]),
                has_head: false,
            }));
        }
    } else if output.status.success() && lines.len() == 3 {
        return Ok(Some(RepoPaths {
            worktree: bytes_to_path(lines[0]),
            git_dir: bytes_to_path(lines[1]),
            common_dir: bytes_to_path(lines[2]),
            has_head: false,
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
    let has_head =
        check_head && optional(&worktree, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_some();
    Ok(Some(RepoPaths {
        worktree,
        git_dir: bytes_to_path(strip_trailing_newline(&git_dir_bytes)),
        common_dir: bytes_to_path(strip_trailing_newline(&common_dir_bytes)),
        has_head,
    }))
}
