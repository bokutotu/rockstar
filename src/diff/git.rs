//! Git/gh commands and diff file reads. Repository watch discovery also uses these helpers.
use super::model::*;
use crate::git_cmd::{self, checked, ensure_success, git};
use anyhow::{Context as _, Result, bail, ensure};
use std::{
    ffi::OsStr,
    fs,
    io::{Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

const MAX_TEXT_BYTES: u64 = 16 * 1024 * 1024;
// Serialize index writes from separate diff sessions; Git also locks against
// other processes. Reads do not hold this lock.
static INDEX_WRITES: Mutex<()> = Mutex::new(());

fn text(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

fn oid(value: &str) -> Result<()> {
    ensure!(
        (value.len() == 40 || value.len() == 64) && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid Git object ID"
    );
    Ok(())
}

fn path(bytes: &[u8]) -> Result<PathBuf> {
    let path = git_cmd::bytes_to_path(bytes);
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|c| matches!(c, Component::Normal(_))),
        "Invalid repository-relative path"
    );
    Ok(path)
}

pub(super) fn load_with_watch_target(
    directory: &Path,
    request: DiffRequest,
) -> Result<(DiffSnapshot, RepositoryWatchTarget)> {
    let repo = git_cmd::resolve_repo_paths(directory, false)?
        .context("The workspace is not inside a Git working tree")?;
    let target = RepositoryWatchTarget {
        worktree: repo.worktree.canonicalize()?,
        git_dir: repo.git_dir.canonicalize()?,
        common_dir: repo.common_dir.canonicalize()?,
    };
    let snapshot = match request {
        DiffRequest::Local(filter) => load_local_diff(&target.worktree, filter)?,
        DiffRequest::PullRequest => load_pr_diff(&target.worktree, None)?,
    };
    Ok((snapshot, target))
}

pub(super) fn tracked_paths(root: &Path) -> Result<Vec<PathBuf>> {
    let data = checked(git(root).args(["ls-files", "--cached", "-z"]))?;
    data.split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
        .map(path)
        .collect()
}

pub(super) fn changes(root: &Path, args: &[&str], section: DiffSection) -> Result<Vec<DiffEntry>> {
    let data = checked(
        git(root)
            .args([
                "diff",
                "--name-status",
                "-z",
                "--find-renames",
                "--no-relative",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=dirty",
            ])
            .args(args)
            .arg("--"),
    )?;
    let mut fields = data.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    while let Some(status) = fields.next() {
        if status.is_empty() {
            continue;
        }
        let kind = match status[0] {
            b'A' => ChangeKind::Added,
            b'D' => ChangeKind::Deleted,
            b'M' => ChangeKind::Modified,
            b'R' => ChangeKind::Renamed,
            b'C' => ChangeKind::Copied,
            b'T' => ChangeKind::TypeChanged,
            b'U' => ChangeKind::Conflict,
            _ => bail!(
                "Unsupported Git change status: {}",
                String::from_utf8_lossy(status)
            ),
        };
        let first = path(fields.next().context("Missing Git change path")?)?;
        let (old_path, new_path) = match kind {
            ChangeKind::Added => (None, Some(first)),
            ChangeKind::Deleted => (Some(first), None),
            ChangeKind::Renamed | ChangeKind::Copied => (
                Some(first),
                Some(path(fields.next().context("Missing rename destination")?)?),
            ),
            _ => (Some(first.clone()), Some(first)),
        };
        entries.push(DiffEntry {
            section,
            old_path,
            new_path,
            kind,
        });
    }
    // Git may emit both U and M for an unresolved path. Never let the M entry
    // turn the conflict into an apparently stageable ordinary modification.
    let conflicts = entries
        .iter()
        .filter(|e| e.kind == ChangeKind::Conflict)
        .map(|e| e.path().to_path_buf())
        .collect::<Vec<_>>();
    entries.retain(|e| e.kind == ChangeKind::Conflict || !conflicts.iter().any(|p| p == e.path()));
    Ok(entries)
}

pub(super) fn load_local_diff(root: &Path, filter: LocalFilter) -> Result<DiffSnapshot> {
    let mut entries = Vec::new();
    if filter != LocalFilter::Unstaged {
        // With no explicit revision, --cached also supports an unborn HEAD.
        entries.extend(changes(root, &["--cached"], DiffSection::Staged)?);
    }
    if filter != LocalFilter::Staged {
        entries.extend(changes(root, &[], DiffSection::Unstaged)?);
        entries.extend(untracked_entries(root, DiffSection::Unstaged)?);
    }
    entries.sort_by(|a, b| {
        a.section
            .cmp(&b.section)
            .then_with(|| a.path().cmp(b.path()))
    });
    Ok(DiffSnapshot {
        root: root.to_path_buf(),
        source: DiffSource::Local(filter),
        entries,
    })
}

fn untracked_entries(root: &Path, section: DiffSection) -> Result<Vec<DiffEntry>> {
    let data = checked(git(root).args(["ls-files", "--others", "--exclude-standard", "-z"]))?;
    data.split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
        .map(|item| {
            // Git reports an untracked embedded repository with a trailing '/'.
            let item = item.strip_suffix(b"/").unwrap_or(item);
            Ok(DiffEntry {
                section,
                old_path: None,
                new_path: Some(path(item)?),
                kind: ChangeKind::Untracked,
            })
        })
        .collect()
}

#[derive(serde::Deserialize)]
struct PrInfo {
    number: u64,
    #[serde(rename = "baseRefOid")]
    base: String,
    #[serde(rename = "headRefOid")]
    head: String,
    url: String,
}

pub(super) fn load_pr_diff(root: &Path, url: Option<&str>) -> Result<DiffSnapshot> {
    let mut command = Command::new("gh");
    command.current_dir(root).env("GH_PROMPT_DISABLED", "1").stdin(Stdio::null())
        .args(["pr", "view"]);
    if let Some(url) = url {
        command.arg(url);
    }
    let data = checked(command.args(["--json", "number,baseRefOid,headRefOid,url"]))?;
    let pr: PrInfo = serde_json::from_slice(&data).context("Invalid PR information from gh")?;
    oid(&pr.base)?;
    oid(&pr.head)?;
    ensure!(pr.number > 0, "Invalid PR number");
    let mut repository = url::Url::parse(&pr.url)?;
    ensure!(
        repository.scheme() == "https"
            && repository.host_str().is_some()
            && repository.username().is_empty()
            && repository.password().is_none(),
        "Invalid PR URL"
    );
    let suffix = format!("/pull/{}", pr.number);
    let repository_path = repository
        .path()
        .strip_suffix(&suffix)
        .context("Invalid PR URL path")?;
    ensure!(
        repository_path.split('/').filter(|s| !s.is_empty()).count() == 2,
        "Invalid PR repository path"
    );
    let repository_path = format!("{repository_path}.git");
    repository.set_path(&repository_path);
    repository.set_query(None);
    repository.set_fragment(None);
    // Fetch the exact snapshot from the base repository (also exposes fork PR
    // heads). Do not update any branch, FETCH_HEAD, tag, submodule, or worktree.
    checked(git(root).args([
        "-c",
        "credential.helper=",
        "-c",
        "credential.helper=!gh auth git-credential",
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        repository.as_str(),
        &pr.base,
        &pr.head,
    ]))?;
    let merge_base = text(
        checked(git(root).args(["merge-base", &pr.base, &pr.head])).context(
            "PR commits have no available common ancestor; a shallow clone may need deepening",
        )?,
    )?;
    oid(&merge_base)?;
    refresh_diff(&DiffSnapshot {
        root: root.to_path_buf(),
        source: DiffSource::PullRequest {
            number: pr.number,
            merge_base_oid: merge_base,
            head_oid: pr.head,
            url: pr.url,
        },
        entries: Vec::new(),
    })
}

pub(super) fn refresh_diff(snapshot: &DiffSnapshot) -> Result<DiffSnapshot> {
    match &snapshot.source {
        DiffSource::Local(filter) => load_local_diff(&snapshot.root, *filter),
        DiffSource::PullRequest { merge_base_oid, .. } => {
            let root = &snapshot.root;
            let mut entries = changes(root, &[merge_base_oid], DiffSection::PullRequest)?;
            for untracked in untracked_entries(root, DiffSection::PullRequest)? {
                // A staged/committed deletion can have an untracked replacement on
                // disk. Show one before/after comparison, not D and ? for one path.
                if let Some(index) = entries.iter().position(|entry| {
                    entry.kind == ChangeKind::Deleted && entry.old_path == untracked.new_path
                }) {
                    let entry = &mut entries[index];
                    entry.new_path = untracked.new_path;
                    entry.kind = ChangeKind::Modified;
                    if let (Ok(before), Ok(after)) = (
                        tree_file(root, merge_base_oid, entry.path()),
                        worktree_file(root, entry.path()),
                    ) {
                        // Binary is only a display marker, not an equality check
                        // for the underlying bytes.
                        let same_content = match (&before.content, &after.content) {
                            (FileContent::Text(before), FileContent::Text(after))
                            | (FileContent::Gitlink(before), FileContent::Gitlink(after)) => before == after,
                            _ => false,
                        };
                        if before.mode == after.mode && same_content {
                            entries.remove(index);
                        } else if before.mode.map(|mode| mode & 0o170000)
                            != after.mode.map(|mode| mode & 0o170000)
                        {
                            entry.kind = ChangeKind::TypeChanged;
                        }
                    }
                } else {
                    entries.push(untracked);
                }
            }
            entries.sort_by(|a, b| a.path().cmp(b.path()));
            Ok(DiffSnapshot {
                root: root.clone(),
                source: snapshot.source.clone(),
                entries,
            })
        }
    }
}

fn head(root: &Path) -> Result<Option<String>> {
    let output = git(root)
        .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .output()?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let value = text(ensure_success("git rev-parse HEAD", output)?)?;
    oid(&value)?;
    Ok(Some(value))
}

fn blob(root: &Path, mode: u32, object: &str) -> Result<FileVersion> {
    oid(object)?;
    if mode == 0o160000 {
        return Ok(FileVersion {
            mode: Some(mode),
            content: FileContent::Gitlink(object.to_owned()),
        });
    }
    let filter_arg = format!("--filter=blob:limit={}", MAX_TEXT_BYTES + 1);
    let mut child = git(root)
        .args(["cat-file", "--batch", &filter_arg])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Could not run git cat-file")?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{object}^{{blob}}");
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("filter") || stderr.contains("unknown option") {
            return blob_legacy(root, mode, object);
        }
        bail!("git cat-file: {}", stderr.trim());
    }
    let stdout = output.stdout;
    let header_end = stdout
        .iter()
        .position(|&b| b == b'\n')
        .context("Invalid git cat-file batch header")?;
    let header = std::str::from_utf8(&stdout[..header_end])?;
    let rest = &stdout[header_end + 1..];
    if header.ends_with(" excluded") {
        bail!("File exceeds the 16 MiB diff display limit (staging is still available)");
    }
    if header.ends_with(" missing") {
        bail!("Git blob {object} is missing");
    }
    let mut parts = header.split_whitespace();
    let (_oid, kind, size_str) = (
        parts.next().context("Invalid git cat-file header")?,
        parts.next().context("Invalid git cat-file header")?,
        parts.next().context("Invalid git cat-file header")?,
    );
    ensure!(kind == "blob", "Expected Git blob, got {kind}");
    let size: usize = size_str.parse()?;
    ensure!(
        size as u64 <= MAX_TEXT_BYTES,
        "File exceeds the 16 MiB diff display limit (staging is still available)"
    );
    ensure!(
        rest.len() == size + 1 && rest[size] == b'\n',
        "Truncated git cat-file blob payload"
    );
    Ok(file_version(mode, rest[..size].to_vec()))
}

fn blob_legacy(root: &Path, mode: u32, object: &str) -> Result<FileVersion> {
    let size: u64 = text(checked(git(root).args(["cat-file", "-s", object]))?)?.parse()?;
    ensure!(
        size <= MAX_TEXT_BYTES,
        "File exceeds the 16 MiB diff display limit (staging is still available)"
    );
    let bytes = checked(git(root).args(["cat-file", "blob", object]))?;
    Ok(file_version(mode, bytes))
}

fn file_version(mode: u32, bytes: Vec<u8>) -> FileVersion {
    let content = if bytes.contains(&0) {
        FileContent::Binary
    } else {
        String::from_utf8(bytes)
            .map(FileContent::Text)
            .unwrap_or(FileContent::Binary)
    };
    FileVersion {
        mode: Some(mode),
        content,
    }
}

pub(super) fn tree_file(root: &Path, revision: &str, file: &Path) -> Result<FileVersion> {
    let data = checked(git(root).args(["ls-tree", "-z", revision, "--"]).arg(file))?;
    if data.is_empty() {
        return Ok(FileVersion::missing());
    }
    let metadata = data
        .split(|byte| *byte == b'\t')
        .next()
        .context("Invalid Git tree entry")?;
    let fields = std::str::from_utf8(metadata)?
        .split_whitespace()
        .collect::<Vec<_>>();
    ensure!(fields.len() == 3, "Invalid Git tree entry");
    blob(root, u32::from_str_radix(fields[0], 8)?, fields[2])
}

fn index_file(root: &Path, file: &Path) -> Result<FileVersion> {
    let data = checked(
        git(root)
            .args(["ls-files", "--stage", "-z", "--"])
            .arg(file),
    )?;
    // A literal pathspec can still match descendants of a directory. Only
    // accept the exact file, never the first child returned by ls-files.
    let metadata = data.split(|byte| *byte == 0).find_map(|record| {
        let tab = record.iter().position(|byte| *byte == b'\t')?;
        (&record[tab + 1..] == file.as_os_str().as_bytes()).then_some(&record[..tab])
    });
    let Some(metadata) = metadata else {
        return Ok(FileVersion::missing());
    };
    let fields = std::str::from_utf8(metadata)?
        .split_whitespace()
        .collect::<Vec<_>>();
    ensure!(
        fields.len() == 3 && fields[2] == "0",
        "Unresolved conflict; refresh the diff after resolving it externally"
    );
    blob(root, u32::from_str_radix(fields[0], 8)?, fields[1])
}

fn worktree_file(root: &Path, file: &Path) -> Result<FileVersion> {
    let absolute = root.join(file);
    let metadata = match fs::symlink_metadata(&absolute) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FileVersion::missing());
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        return Ok(file_version(
            0o120000,
            fs::read_link(absolute)?.into_os_string().into_vec(),
        ));
    }
    if metadata.is_dir() {
        // Deinitialized submodules have no checkout: preserve the index OID.
        if !absolute.join(".git").exists() {
            let version = index_file(root, file)?;
            ensure!(
                matches!(version.content, FileContent::Gitlink(_)),
                "The selected path is now a directory; refresh the diff"
            );
            return Ok(version);
        }
        let commit = head(&absolute)?.context("Submodule has no commit")?;
        return Ok(FileVersion {
            mode: Some(0o160000),
            content: FileContent::Gitlink(commit),
        });
    }
    ensure!(
        metadata.is_file(),
        "Only regular files, symlinks, and submodules can be displayed"
    );
    ensure!(
        metadata.len() <= MAX_TEXT_BYTES,
        "File exceeds the 16 MiB diff display limit (staging is still available)"
    );
    let mode = if metadata.permissions().mode() & 0o111 != 0 {
        0o100755
    } else {
        0o100644
    };
    let mut bytes = Vec::new();
    fs::File::open(absolute)?
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_TEXT_BYTES,
        "File grew beyond the diff display limit"
    );
    Ok(file_version(mode, bytes))
}

pub(super) fn load_document(snapshot: &DiffSnapshot, entry: &DiffEntry) -> Result<DiffDocument> {
    ensure!(
        entry.kind != ChangeKind::Conflict,
        "Unresolved conflict. Three-way comparison and conflict staging are not supported; resolve it externally, then press r."
    );
    let root = &snapshot.root;
    let before = match (&snapshot.source, entry.section, &entry.old_path) {
        (_, _, None) => FileVersion::missing(),
        (DiffSource::Local(_), DiffSection::Staged, Some(file)) => match head(root)? {
            Some(head) => tree_file(root, &head, file)?,
            None => FileVersion::missing(),
        },
        (DiffSource::Local(_), DiffSection::Unstaged, Some(file)) => index_file(root, file)?,
        (DiffSource::PullRequest { merge_base_oid, .. }, DiffSection::PullRequest, Some(file)) => {
            tree_file(root, merge_base_oid, file)?
        }
        _ => bail!("Invalid diff comparison"),
    };
    let after = match (&snapshot.source, entry.section, &entry.new_path) {
        (_, _, None) => FileVersion::missing(),
        (DiffSource::Local(_), DiffSection::Staged, Some(file)) => index_file(root, file)?,
        (DiffSource::Local(_), DiffSection::Unstaged, Some(file)) => worktree_file(root, file)?,
        (DiffSource::PullRequest { .. }, DiffSection::PullRequest, Some(file)) => {
            worktree_file(root, file)?
        }
        _ => bail!("Invalid diff comparison"),
    };
    Ok(DiffDocument::new(before, after))
}

pub(super) fn validate_action(
    snapshot: &DiffSnapshot,
    entry: &DiffEntry,
    action: IndexAction,
) -> Result<()> {
    ensure!(
        matches!(snapshot.source, DiffSource::Local(_)),
        "Open :diff to stage local changes instead of the PR comparison"
    );
    ensure!(
        entry.kind != ChangeKind::Conflict,
        "Resolve conflicts externally before staging or unstaging"
    );
    let section = match action {
        IndexAction::Stage => DiffSection::Unstaged,
        IndexAction::Unstage => DiffSection::Staged,
    };
    ensure!(
        entry.section == section,
        "Select a file in {} first",
        section.label()
    );
    Ok(())
}

pub(super) fn update_index(
    snapshot: &DiffSnapshot,
    entry: &DiffEntry,
    action: IndexAction,
) -> Result<()> {
    validate_action(snapshot, entry, action)?;
    let _guard = INDEX_WRITES
        .lock()
        .map_err(|_| anyhow::anyhow!("Git index writer unavailable"))?;
    let current = load_local_diff(&snapshot.root, LocalFilter::All)?;
    ensure!(
        current.entries.contains(entry),
        "The selected change has moved or disappeared; refresh and select it again"
    );
    let paths: Vec<&OsStr> = if entry.kind == ChangeKind::Renamed {
        entry
            .old_path
            .iter()
            .chain(entry.new_path.iter())
            .map(|p| p.as_os_str())
            .collect()
    } else {
        vec![entry.path().as_os_str()]
    };
    // Git pathspecs also recurse through directories, even with --literal-pathspecs.
    // Do not accidentally mutate neighbouring entries in a file/directory replacement.
    for file in &paths {
        let tracked = checked(git(&snapshot.root).args(["ls-files", "-z", "--"]).arg(file))?;
        ensure!(
            tracked
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .all(|p| p == file.as_bytes()),
            "This path now contains other tracked files; handle the directory/file replacement with Git directly"
        );
    }
    match action {
        IndexAction::Stage if entry.kind == ChangeKind::Deleted => {
            checked(
                git(&snapshot.root)
                    .args(["update-index", "--force-remove", "--"])
                    .args(paths),
            )?;
        }
        IndexAction::Stage => {
            for file in &paths {
                let absolute = snapshot.root.join(file);
                if fs::symlink_metadata(&absolute).is_ok_and(|m| m.is_dir()) {
                    ensure!(
                        absolute.join(".git").exists()
                            || matches!(
                                index_file(&snapshot.root, Path::new(file))?.content,
                                FileContent::Gitlink(_)
                            ),
                        "The selected path is now a directory; refresh the diff"
                    );
                }
            }
            checked(git(&snapshot.root).args(["add", "--all", "--"]).args(paths))?;
        }
        IndexAction::Unstage => {
            if let Some(head) = head(&snapshot.root)? {
                for file in &paths {
                    let tree = checked(
                        git(&snapshot.root)
                            .args(["ls-tree", "-z", &head, "--"])
                            .arg(file),
                    )?;
                    ensure!(
                        !tree.starts_with(b"040000 "),
                        "HEAD contains a directory at this path; handle the directory/file replacement with Git directly"
                    );
                }
                checked(
                    git(&snapshot.root)
                        .args(["restore", "--staged", "--source"])
                        .arg(head)
                        .arg("--")
                        .args(paths),
                )?;
            } else {
                checked(
                    git(&snapshot.root)
                        .args(["rm", "--cached", "--force", "--ignore-unmatch", "--"])
                        .args(paths),
                )?;
            }
        }
    }
    Ok(())
}
