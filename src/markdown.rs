//! The Markdown renderer shared by chat messages and source documentation.
use gpui_kit::{
    App, AppContext as _, ClickEvent, Entity, FocusHandle, MouseButton, Window,
    base::{TextView, TextViewState},
};
use lsp_types::Position;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use url::Url;

use crate::{math::MathPlugin, media::markdown::MediaPlugin, mermaid::MermaidPlugin};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenLink {
    pub(crate) url: String,
    pub(crate) base: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkTarget {
    pub(crate) path: PathBuf,
    pub(crate) position: Option<Position>,
}

pub(crate) type LinkHandler = Arc<dyn Fn(OpenLink, &mut Window, &mut App) + Send + Sync>;

pub(crate) struct MarkdownContent {
    document: Entity<TextViewState>,
    base_dir: PathBuf,
    inline_math: MathPlugin,
    block_math: MathPlugin,
    mermaid: MermaidPlugin,
    media: MediaPlugin,
    source: String,
}

impl MarkdownContent {
    pub(crate) fn new(source: &str, base_dir: &Path, cx: &mut App) -> Self {
        let document = cx.new(|cx| TextViewState::markdown(source, cx).selectable(true));
        Self {
            inline_math: MathPlugin::inline(&document),
            block_math: MathPlugin::block(&document),
            mermaid: MermaidPlugin::new(&document),
            media: MediaPlugin::new(&document, base_dir),
            base_dir: base_dir.to_path_buf(),
            source: source.to_owned(),
            document,
        }
    }

    pub(crate) fn view(&self, on_link: Option<LinkHandler>) -> TextView {
        let view = TextView::new(&self.document)
            .plugin(self.inline_math.clone())
            .plugin(self.block_math.clone())
            .plugin(self.mermaid.clone())
            .plugin(self.media.clone())
            .plugin(self.media.block())
            .image_source(self.media.image_resolver());
        if let Some(on_link) = on_link {
            let base = self.base_dir.clone();
            view.on_link_click(move |url, event, window, cx| {
                if should_activate_link(event) {
                    on_link(
                        OpenLink {
                            url: url.to_string(),
                            base: base.clone(),
                        },
                        window,
                        cx,
                    );
                }
            })
        } else {
            view
        }
    }

    pub(crate) fn append_text(&mut self, text: &str, cx: &mut App) {
        self.source.push_str(text);
        self.media.appended(&self.source, cx);
        self.document
            .update(cx, |document, cx| document.push_str(text, cx));
    }

    pub(crate) fn set_text(&mut self, text: &str, cx: &mut App) {
        if text == self.source { return; }
        if !text.starts_with(&self.source) {
            self.media.reconcile(text, cx);
        } else {
            self.media.appended(text, cx);
        }
        self.source = text.to_owned();
        self.document
            .update(cx, |document, cx| document.set_text(text, cx));
    }

    pub(crate) fn set_visible(&self, visible: bool, cx: &mut App) {
        self.media.set_visible(visible, cx);
    }

    pub(crate) fn shutdown(&self, cx: &mut App) {
        self.media.shutdown(cx);
    }

    pub(crate) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.document.read(cx).focus_handle().clone()
    }

    pub(crate) fn document(&self) -> &Entity<TextViewState> {
        &self.document
    }
}

fn should_activate_link(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(click) => {
            matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
        }
        ClickEvent::Keyboard(_) => true,
        ClickEvent::Touch(click) => !click.long_press,
    }
}

/// Resolve a Markdown link target to an existing regular file under `root`.
/// Supports `file://` URIs (with `#L10` / `#L10-L20` / `#L10C5` or `:line[:col]`),
/// absolute paths (including `/abs/path:18`), and paths relative to `base`.
pub(crate) fn resolve_workspace_link(raw: &str, base: &Path, root: &Path) -> Option<LinkTarget> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('\0') || raw.starts_with("//") || raw.starts_with('#') {
        return None;
    }
    let canonical_root = root.canonicalize().ok()?;

    if raw.starts_with("file://") {
        let url = Url::parse(raw).ok()?;
        let fragment_pos = url.fragment().and_then(parse_fragment_position);
        let path = url.to_file_path().ok()?;
        return resolve_candidate(&path, fragment_pos, &canonical_root);
    }

    let (path_part, fragment) = match raw.split_once('#') {
        Some((path, frag)) => (path, Some(frag)),
        None => (raw, None),
    };
    if path_part.is_empty() || has_external_scheme(path_part) {
        return None;
    }
    let fragment_pos = fragment.and_then(parse_fragment_position);

    // Try literal filesystem path first so filenames with '%' survive, then fall
    // back to URL-decoded resolution for percent-encoded paths like `%20`.
    let literal = resolve_path(path_part, base);
    if let Some(target) = resolve_candidate(&literal, fragment_pos, &canonical_root) {
        return Some(target);
    }
    if let Some(decoded) = resolve_percent_encoded_path(path_part, base)
        && decoded != literal
    {
        return resolve_candidate(&decoded, fragment_pos, &canonical_root);
    }
    None
}

fn has_external_scheme(path_part: &str) -> bool {
    if path_part.contains("://") {
        return true;
    }
    if path_part.starts_with('/') || path_part.starts_with("./") || path_part.starts_with("../") {
        return false;
    }
    let Some((prefix, rest)) = path_part.split_once(':') else {
        return false;
    };
    if prefix.is_empty() || prefix.contains('/') || prefix.contains('.') {
        return false;
    }
    let is_rfc_scheme = prefix.as_bytes()[0].is_ascii_alphabetic()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    // A filename without extension like `Makefile:10` has a numeric location after `:`.
    is_rfc_scheme && parse_colon_position(rest).is_none()
}

fn resolve_path(path_part: &str, base: &Path) -> PathBuf {
    let path = Path::new(path_part);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn resolve_percent_encoded_path(path_part: &str, base: &Path) -> Option<PathBuf> {
    if !path_part.contains('%') {
        return None;
    }
    let base_url = Url::from_directory_path(base).ok()?;
    let url = base_url.join(path_part).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    url.to_file_path().ok()
}

fn resolve_candidate(
    candidate: &Path,
    fragment_pos: Option<Position>,
    canonical_root: &Path,
) -> Option<LinkTarget> {
    if let Some(path) = canonical_file_in_root(candidate, canonical_root) {
        return Some(LinkTarget {
            path,
            position: fragment_pos,
        });
    }
    let raw = candidate.to_str()?;
    let (stripped, colon_pos) = split_colon_location(raw)?;
    let path = canonical_file_in_root(Path::new(stripped), canonical_root)?;
    Some(LinkTarget {
        path,
        position: fragment_pos.or(Some(colon_pos)),
    })
}

fn canonical_file_in_root(path: &Path, canonical_root: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    (canonical.starts_with(canonical_root) && canonical.is_file()).then_some(canonical)
}

fn parse_fragment_position(fragment: &str) -> Option<Position> {
    let start = fragment.split('-').next()?;
    let rest = start
        .strip_prefix('L')
        .or_else(|| start.strip_prefix('l'))
        .unwrap_or(start);
    if let Some((line, col)) = rest
        .split_once('C')
        .or_else(|| rest.split_once('c'))
        .or_else(|| rest.split_once(':'))
    {
        return make_position(line, Some(col));
    }
    make_position(rest, None)
}

fn split_colon_location(path: &str) -> Option<(&str, Position)> {
    let file_name_start = path.rfind('/').map_or(0, |index| index + 1);
    let tail = &path[file_name_start..];
    for (rel_index, _) in tail.match_indices(':') {
        let split_at = file_name_start + rel_index;
        if split_at == 0 {
            continue;
        }
        if let Some(position) = parse_colon_position(&path[split_at + 1..]) {
            return Some((&path[..split_at], position));
        }
    }
    None
}

fn parse_colon_position(suffix: &str) -> Option<Position> {
    let start = suffix.split('-').next()?;
    if let Some((line, col)) = start.split_once(':') {
        make_position(line, Some(col))
    } else {
        make_position(start, None)
    }
}

fn make_position(line: &str, col: Option<&str>) -> Option<Position> {
    let line: u32 = line.parse().ok()?;
    if line == 0 {
        return None;
    }
    let character = match col {
        Some(col) => {
            let col: u32 = col.parse().ok()?;
            if col == 0 {
                return None;
            }
            col - 1
        }
        None => 0,
    };
    Some(Position::new(line - 1, character))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct TempWorkspace {
        dir: PathBuf,
    }

    impl TempWorkspace {
        fn new(name: &str) -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "rockstar-markdown-link-{name}-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }

        fn write(&self, rel: &str, contents: &str) -> PathBuf {
            let path = self.dir.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, contents).unwrap();
            path.canonicalize().unwrap()
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn resolves_agy_file_uris_with_and_without_line_fragments() {
        let ws = TempWorkspace::new("agy");
        let file = ws.write("src/workspace.rs", "fn main() {}\n");
        let uri = Url::from_file_path(&file).unwrap();

        let plain = resolve_workspace_link(uri.as_str(), &ws.dir, &ws.dir).unwrap();
        assert_eq!(plain, LinkTarget { path: file.clone(), position: None });

        let single = resolve_workspace_link(&format!("{uri}#L10"), &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            single,
            LinkTarget {
                path: file.clone(),
                position: Some(Position::new(9, 0)),
            }
        );

        let range = resolve_workspace_link(&format!("{uri}#L10-L20"), &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            range,
            LinkTarget {
                path: file.clone(),
                position: Some(Position::new(9, 0)),
            }
        );

        let col = resolve_workspace_link(&format!("{uri}#L10C5-L20C8"), &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            col,
            LinkTarget {
                path: file,
                position: Some(Position::new(9, 4)),
            }
        );
    }

    #[test]
    fn resolves_codex_absolute_paths_with_colon_line_and_column() {
        let ws = TempWorkspace::new("codex");
        let file = ws.write("backend/src/Routes.hs", "module Routes where\n");

        let with_line =
            resolve_workspace_link(&format!("{}:18", file.display()), &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            with_line,
            LinkTarget {
                path: file.clone(),
                position: Some(Position::new(17, 0)),
            }
        );

        let with_col =
            resolve_workspace_link(&format!("{}:18:5", file.display()), &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            with_col,
            LinkTarget {
                path: file.clone(),
                position: Some(Position::new(17, 4)),
            }
        );

        let with_range =
            resolve_workspace_link(&format!("{}:18-24", file.display()), &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            with_range,
            LinkTarget {
                path: file,
                position: Some(Position::new(17, 0)),
            }
        );
    }

    #[test]
    fn resolves_pi_relative_paths_and_percent_encoded_names() {
        let ws = TempWorkspace::new("pi");
        let file = ws.write("infra/access.tf", "resource {}\n");
        let spaced = ws.write("docs/my notes.md", "# Notes\n");
        let makefile = ws.write("Makefile", "all:\n");

        let rel = resolve_workspace_link("infra/access.tf#L21", &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            rel,
            LinkTarget {
                path: file.clone(),
                position: Some(Position::new(20, 0)),
            }
        );

        let from_subdir =
            resolve_workspace_link("../infra/access.tf", &ws.dir.join("docs"), &ws.dir).unwrap();
        assert_eq!(
            from_subdir,
            LinkTarget {
                path: file,
                position: None,
            }
        );

        let encoded = resolve_workspace_link("docs/my%20notes.md#L2", &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            encoded,
            LinkTarget {
                path: spaced,
                position: Some(Position::new(1, 0)),
            }
        );

        let no_ext = resolve_workspace_link("Makefile:1", &ws.dir, &ws.dir).unwrap();
        assert_eq!(
            no_ext,
            LinkTarget {
                path: makefile,
                position: Some(Position::new(0, 0)),
            }
        );
    }

    #[test]
    fn rejects_external_urls_directories_missing_files_and_paths_outside_root() {
        let ws = TempWorkspace::new("scope");
        let outside = TempWorkspace::new("outside");
        let outside_file = outside.write("secret.txt", "nope\n");
        ws.write("src/lib.rs", "");

        assert!(resolve_workspace_link("https://example.com/a.rs", &ws.dir, &ws.dir).is_none());
        assert!(resolve_workspace_link("mailto:test@example.com", &ws.dir, &ws.dir).is_none());
        assert!(resolve_workspace_link("#heading", &ws.dir, &ws.dir).is_none());
        assert!(resolve_workspace_link("src", &ws.dir, &ws.dir).is_none());
        assert!(resolve_workspace_link("src/missing.rs", &ws.dir, &ws.dir).is_none());
        assert!(
            resolve_workspace_link(&outside_file.display().to_string(), &ws.dir, &ws.dir).is_none()
        );
        let outside_uri = Url::from_file_path(&outside_file).unwrap();
        assert!(resolve_workspace_link(outside_uri.as_str(), &ws.dir, &ws.dir).is_none());
    }
}
