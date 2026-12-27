# Vendored dependencies

## Material Icon Theme 5.41.0

Source: [material-icon-theme@5.41.0](https://registry.npmjs.org/material-icon-theme/-/material-icon-theme-5.41.0.tgz)
([MIT](material-icon-theme/LICENSE)). Keep `icons/`, `dist/material-icons.json` and
`LICENSE` together, unchanged from the npm archive. `build.rs` embeds the SVGs and
license and generates the file tree's lookup tables without Node.js or network access.

## latex-rust 3.0.1

Source: the crates.io `latex-rust` 3.0.1 release (MIT / Apache-2.0).

Local patches in `vendor/latex-rust/src/`:

- `layout/engine.rs` & `render/svg/render.rs`: fall back to `<text font-family="Noto Sans CJK JP, sans-serif">` for characters absent from STIX Two Math (Japanese/CJK/fullwidth), render undefined `\ref`/`\eqref` labels as upright text instead of failing, and add common symbols/delimiters (`\coloneqq`, `\lbrace`, `\llbracket`, `\varGamma`, `\degree`, etc.).
- `parser/parse/drive.rs` & `parser/parse.rs`: support starred/extended environments (`align*`, `equation*`, `gather*`, `gathered`, `multline*`, `smallmatrix`, `dcases`, `rcases`, `pmatrix*`, `subarray`, etc.), optional `[t]`/`[r]` alignment brackets, `\\[6pt]`/`\\*` row-break options, `\operatorname*` and `\,` inside `\operatorname`, `\middle`, `~` non-breaking space, and common AMS/mathtools commands.
- `parser/text.rs` & `parser/token.rs`: support `\textnormal`, `\textup`, `\hbox`, `\emph`, `\shortintertext`, text accents (`\'`, `\"`), spacing commands, and literal `_`/`%`/`#`/`&` inside `\text{...}`.
- `color.rs` & `dim.rs`: case-insensitive named colors, `#hex` specs, `xcolor` mixes (`red!50!blue`), and `ex`/`cm`/`mm`/`in`/`px`/`pc` units.

## gpui-pre-linux 0.3.10

Source: the crates.io `gpui-pre-linux` 0.3.10 release (Apache-2.0).
`Cargo.toml`, `LICENSE-APACHE`, and `src/` are copied from that release.

The X11 backend previously discarded `update_ime_position` calls while composing.
Rockstar now requests an IME coordinate update after the focused chat input is
painted. Those updates must also reach XIM while composing, so that wrapping,
scrolling, and resizing cannot leave the candidate window at an old position.

Changes in `src/linux/x11/` and `src/linux/wayland/window.rs`:

- Allow position updates during composition.
- Extract the logical-to-physical XIM spot conversion, preserving signed
  coordinates and saturating at the protocol's signed 16-bit limit.
- Test cursor movement and display scaling in that conversion.
- Bypass XIM key forwarding when the focused element does not accept text input
  (e.g. Vim Normal/Visual mode), while keeping forwarded key press/release pairs
  balanced and resetting lingering composition on `FocusLost`.
- Check focused text input eligibility (`query_accepts_focused_text_input`) on
  both X11 and Wayland so unfocused or read-only inputs never intercept keys or
  receive stray IME commits.

The application-side notification lives in `src/chat/ime.rs`.

Run the backend regression tests with:

```sh
cargo test -p gpui-pre-linux ime_spot
```

Remove this patch when upgrading to a release that allows post-layout IME
position updates during composition, and rerun the X11 integration test.

## gpui-base 0.8.1

Source: the crates.io `gpui-base` 0.8.1 release (Apache-2.0). The original
manifest, license, sources, tests and benches are retained. Cargo's registry
cache is not modified; the root manifest selects this copy with `[patch.crates-io]`.

The native editor is still used for editing, completion, hover, diagnostics and
syntax highlighting. These local extensions provide the missing display layer:

- `EditorAnnotation` / `set_annotations`: inline labels and clickable rows above
  source lines, without inserting text into the rope or undo history.
- Display-map block rows and inline-fragment shaping: cursor, selection, hit
  testing, scrolling and IME coordinates include the annotations. Fileview uses
  unwrapped source lines; annotation-aware soft wrapping is not implemented.
- `AnnotationClick` returns an opaque host action ID. Rockstar resolves lens
  labels during analysis and executes the command only on a click.
- `set_semantic_tokens` accepts host-fetched tokens. Rockstar's file editor
  uses Tree-sitter alone for syntax colors and does not call this API.
- Completion acceptance checks the document revision and cursor, validates
  ranges, and applies the primary/additional edits against one source snapshot.
- `is_composing` lets the host avoid displaying analysis for committed text over
  temporary IME preedit. Annotations invalidated by preedit are restored after
  cancellation or refreshed after commit.
- `EntityInputHandler::accepts_text_input` returns `is_editable()`, so read-only
  and disabled inputs (such as FileView in Normal/Visual mode) disable native
  IME routing.
- `set_selection_reversed` lets FileView place the caret at the active end of a
  Vim Visual selection, including a row in a block selection, without changing
  the selected text or removing additional selections.
- `set_manual_folds` publishes FileView-owned closed fold ranges independently
  of syntax-derived folding, so Vim manual folds and their open/closed state
  share the native editor's display map and hit testing.

Markdown parsing in `src/text/format/md_parser.rs` replaces `markdown::to_mdast`
with a two-pass CommonMark + GFM + Math byte scanner (removing `vendor/markdown`).
It preserves content on opening/closing `$$` lines, treats standalone single-line
`$$...$$` and `\[...\]` as display math, supports `\(...\)`, tracks `\text{...}`
nested `$`, guards English and Japanese currency against false math spans, and
keeps `|` / `\|` inside math spans intact in GFM tables. `src/text/inline_object.rs`
also clamps sub-pixel Taffy rounding overshoot on descenderless inline math baselines.

Markdown's inline parser also gives media extensions a complete paired
`<audio>`/`<video>` element, including `<source>` children and fallback text.
It preserves the full source span for selection/copy and retains the previous
HTML handling when no extension claims the element. Rockstar's integration is
in `src/media/markdown.rs`; the documentation media test exercises copying and
source-relative loading through the production renderer.

Application integration and protocol adapters are in `src/lsp/` and
`src/file_view/lsp.rs`. Tests and the reviewed screenshot are described in
`tests/README.md`. Re-run both the production UI suite and
`python3 tests/ime_x11.py --lsp` when updating this dependency. Remove the patch
once equivalent APIs and coordinate handling are available upstream.
