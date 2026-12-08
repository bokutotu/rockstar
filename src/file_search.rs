//! Workspace file listing and fuzzy matching for `@` file mentions.
//!
//! pi's RPC mode has no file listing command, so Rockstar walks the workspace
//! itself, the same way pi's TUI does with `fd`: hidden files are included and
//! `.gitignore` rules are respected.
use std::{path::Path, process::Command};

use ignore::WalkBuilder;

/// Stop walking huge trees; matches past this point are rarely useful.
const MAX_ENTRIES: usize = 50_000;

/// Lists the files and directories under `root` as `/`-separated relative
/// paths. Directories end with `/`.
pub(crate) fn scan(root: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    let walker = WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let mut path = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            path.push('/');
        }
        paths.push(path);
        if paths.len() >= MAX_ENTRIES {
            break;
        }
    }
    paths.sort();
    paths
}

/// Telescope-style file list: tracked files (even if now ignored) plus untracked,
/// non-ignored files. Outside Git, use the same ignore-aware walker as mentions.
pub(crate) fn project_files(root: &Path) -> anyhow::Result<Vec<String>> {
    if let Ok(output) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ])
        .output()
        && output.status.success()
    {
        let mut files = output
            .stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .filter(|p| root.join(p).is_file())
            .collect::<Vec<_>>();
        files.sort();
        files.dedup();
        return Ok(files);
    }
    let mut paths = Vec::new();
    for entry in WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
    {
        let entry = entry?;
        if entry.depth() > 0 && entry.path().is_file() {
            paths.push(
                entry
                    .path()
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        if paths.len() >= MAX_ENTRIES {
            break;
        }
    }
    paths.sort();
    Ok(paths)
}

/// Finds the `@` mention being typed at `cursor` (a byte offset into `text`).
///
/// Returns the byte offset of the `@` and the query after it. A mention starts
/// a whitespace-separated word, so `user@example.com` is not one.
pub(crate) fn mention_at(text: &str, cursor: usize) -> Option<(usize, &str)> {
    let before = text.get(..cursor)?;
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(index, c)| index + c.len_utf8());
    let query = before[start..].strip_prefix('@')?;
    Some((start, query))
}

/// The text that replaces an `@query` mention when `path` is chosen.
pub(crate) fn mention_text(path: &str) -> String {
    let mention = if path.contains(char::is_whitespace) {
        format!("@\"{path}\"")
    } else {
        format!("@{path}")
    };
    // Keep completing inside a directory; finish the word after a file.
    if path.ends_with('/') {
        mention
    } else {
        mention + " "
    }
}

/// Returns indices of up to `limit` items matching `query`, best first.
pub(crate) fn fuzzy_match_indices<'a, I>(items: I, query: &str, limit: usize) -> Vec<usize>
where
    I: IntoIterator<Item = &'a str>,
{
    if limit == 0 {
        return Vec::new();
    }
    let query_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let query_str: String = query_chars.iter().collect();
    let query_ascii = query_str.is_ascii().then_some(query_str.as_bytes());
    let mut scored: Vec<(i64, usize, &str)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(index, label)| {
            score(&query_chars, &query_str, query_ascii, label)
                .map(|score| (score, index, label))
        })
        .collect();
    let cmp = |(a_score, a_idx, a): &(i64, usize, &str),
               (b_score, b_idx, b): &(i64, usize, &str)| {
        b_score
            .cmp(a_score)
            .then_with(|| a.len().cmp(&b.len()))
            .then_with(|| a.cmp(b))
            .then_with(|| a_idx.cmp(b_idx))
    };
    if limit < scored.len() {
        scored.select_nth_unstable_by(limit - 1, cmp);
        scored.truncate(limit);
    }
    scored.sort_by(cmp);
    scored.into_iter().map(|(_, index, _)| index).collect()
}

/// Returns up to `limit` paths matching `query`, best first.
pub(crate) fn fuzzy_match(paths: &[String], query: &str, limit: usize) -> Vec<String> {
    fuzzy_match_indices(paths.iter().map(String::as_str), query, limit)
        .into_iter()
        .map(|index| paths[index].clone())
        .collect()
}

fn starts_with_ascii_lower(haystack: &[u8], needle_lower: &[u8]) -> bool {
    haystack.len() >= needle_lower.len()
        && haystack
            .iter()
            .zip(needle_lower)
            .all(|(&h, &n)| h.to_ascii_lowercase() == n)
}

fn contains_ascii_lower(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let last_start = haystack.len() - needle_lower.len();
    for i in 0..=last_start {
        if haystack[i].to_ascii_lowercase() == first
            && haystack[i + 1..i + needle_lower.len()]
                .iter()
                .zip(&needle_lower[1..])
                .all(|(&h, &n)| h.to_ascii_lowercase() == n)
        {
            return true;
        }
    }
    false
}

/// Scores `path` against a lowercase `query`; `None` if it does not match.
fn score(query: &[char], query_str: &str, query_ascii: Option<&[u8]>, path: &str) -> Option<i64> {
    let depth = path.trim_end_matches('/').matches('/').count() as i64;
    if query.is_empty() {
        // Without a query, show the shallowest entries first.
        return Some(-depth * 10);
    }

    if let Some(qb) = query_ascii
        && path.is_ascii()
    {
        let bytes = path.as_bytes();
        let name_start = bytes[..bytes.len().saturating_sub(1)]
            .iter()
            .rposition(|&b| b == b'/')
            .map_or(0, |index| index + 1);

        let mut score = 0i64;
        let mut next = 0;
        let mut previous: Option<usize> = None;
        for &wanted in qb {
            let offset = bytes[next..]
                .iter()
                .position(|&b| b.to_ascii_lowercase() == wanted)?;
            let index = next + offset;
            let at_word_start =
                index == 0 || matches!(bytes[index - 1], b'/' | b'_' | b'-' | b'.' | b' ');
            score += 1;
            if at_word_start {
                score += 8;
            }
            if previous.is_some_and(|previous| previous + 1 == index) {
                score += 5;
            }
            if index >= name_start {
                score += 2;
            }
            previous = Some(index);
            next = index + 1;
        }

        let name = &bytes[name_start..];
        if starts_with_ascii_lower(name, qb) {
            score += 40;
        } else if contains_ascii_lower(name, qb) {
            score += 25;
        } else if contains_ascii_lower(bytes, qb) {
            score += 15;
        }
        return Some(score - depth);
    }

    let chars: Vec<char> = path.chars().flat_map(char::to_lowercase).collect();
    let name_start = chars[..chars.len().saturating_sub(1)]
        .iter()
        .rposition(|&c| c == '/')
        .map_or(0, |index| index + 1);

    // Greedy subsequence match, rewarding word starts and consecutive runs.
    let mut score = 0i64;
    let mut next = 0;
    let mut previous: Option<usize> = None;
    for &wanted in query {
        let index = next + chars[next..].iter().position(|&c| c == wanted)?;
        let at_word_start = index == 0 || matches!(chars[index - 1], '/' | '_' | '-' | '.' | ' ');
        score += 1;
        if at_word_start {
            score += 8;
        }
        if previous.is_some_and(|previous| previous + 1 == index) {
            score += 5;
        }
        if index >= name_start {
            score += 2;
        }
        previous = Some(index);
        next = index + 1;
    }

    let name: String = chars[name_start..].iter().collect();
    if name.starts_with(query_str) {
        score += 40;
    } else if name.contains(query_str) {
        score += 25;
    } else if chars.iter().collect::<String>().contains(query_str) {
        score += 15;
    }
    Some(score - depth)
}
