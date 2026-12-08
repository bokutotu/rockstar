//! Language selection and the boundary between source bytes and LSP positions.
use anyhow::{Result, anyhow, bail};
use lsp_types::{Position, TextEdit, Uri};
use serde_json::{Value, json};
use std::{ops::Range, path::Path};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ServerKind {
    Rust,
    Haskell,
    TypeScript,
    Terraform,
    Ccls,
    Nix,
}

impl ServerKind {
    pub(crate) fn command(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::Rust => ("rust-analyzer", &[]),
            Self::Haskell => ("haskell-language-server-wrapper", &["--lsp"]),
            Self::TypeScript => ("typescript-language-server", &["--stdio"]),
            Self::Terraform => ("terraform-ls", &["serve"]),
            Self::Ccls => ("ccls", &[]),
            Self::Nix => ("nixd", &[]),
        }
    }
}

pub(crate) fn language(path: &Path) -> Option<(&'static str, ServerKind)> {
    use ServerKind::*;
    let name = path.file_name()?.to_str()?;
    if name.ends_with(".tf.json") {
        return Some(("terraform", Terraform));
    }
    if name.ends_with(".tfvars.json") {
        return Some(("terraform-vars", Terraform));
    }
    Some(match path.extension()?.to_str()? {
        "rs" => ("rust", Rust),
        "hs" | "hsc" => ("haskell", Haskell),
        "lhs" => ("literate haskell", Haskell),
        "cabal" => ("cabal", Haskell),
        "ts" | "mts" | "cts" => ("typescript", TypeScript),
        "tsx" => ("typescriptreact", TypeScript),
        "tf" => ("terraform", Terraform),
        "tfvars" => ("terraform-vars", Terraform),
        "c" | "h" => ("c", Ccls),
        "cc" | "cpp" | "cxx" | "c++" | "C" | "hh" | "hpp" | "hxx" | "h++" | "H" => ("cpp", Ccls),
        "cu" | "cuh" => ("cuda", Ccls),
        "nix" => ("nix", Nix),
        _ => return None,
    })
}

pub(crate) fn uri(path: &Path) -> Result<Uri> {
    let url = url::Url::from_file_path(path)
        .map_err(|_| anyhow!("Not an absolute file path: {}", path.display()))?;
    Ok(url.as_str().parse()?)
}
pub(crate) fn path(uri: &Uri) -> Result<std::path::PathBuf> {
    url::Url::parse(uri.as_str())?
        .to_file_path()
        .map_err(|_| anyhow!("Not a local file URI: {}", uri.as_str()))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Encoding {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}
impl Encoding {
    pub(crate) fn from_initialize(result: &Value) -> Result<Self> {
        match result
            .pointer("/capabilities/positionEncoding")
            .or_else(|| result.get("offsetEncoding"))
            .and_then(Value::as_str)
            .unwrap_or("utf-16")
        {
            "utf-8" => Ok(Self::Utf8),
            "utf-16" => Ok(Self::Utf16),
            "utf-32" => Ok(Self::Utf32),
            other => bail!("Unsupported LSP position encoding: {other}"),
        }
    }
    pub(crate) fn width(self, c: char) -> usize {
        match self {
            Self::Utf8 => c.len_utf8(),
            Self::Utf16 => c.len_utf16(),
            Self::Utf32 => 1,
        }
    }
    pub(crate) fn position_with_starts(
        self,
        text: &str,
        line_starts: &[usize],
        offset: usize,
    ) -> Result<Position> {
        if offset > text.len() || !text.is_char_boundary(offset) {
            bail!("Invalid source offset {offset}");
        }
        let line = line_starts
            .partition_point(|&s| s <= offset)
            .saturating_sub(1);
        let start = line_starts.get(line).copied().unwrap_or(0);
        let slice = &text[start..offset];
        let character = if self == Self::Utf8 || slice.is_ascii() {
            slice.len()
        } else {
            slice.chars().map(|c| self.width(c)).sum()
        };
        Ok(Position::new(line.try_into()?, character.try_into()?))
    }
    pub(crate) fn position(self, text: &str, offset: usize) -> Result<Position> {
        if offset > text.len() || !text.is_char_boundary(offset) {
            bail!("Invalid source offset {offset}");
        }
        let prefix = &text[..offset];
        let line = prefix.bytes().filter(|&c| c == b'\n').count();
        let start = prefix.rfind('\n').map_or(0, |at| at + 1);
        Ok(Position::new(
            line.try_into()?,
            prefix[start..]
                .chars()
                .map(|c| self.width(c))
                .sum::<usize>()
                .try_into()?,
        ))
    }
    pub(crate) fn offset_with_starts(
        self,
        text: &str,
        line_starts: &[usize],
        pos: Position,
    ) -> Result<usize> {
        let line_idx = pos.line as usize;
        let &start = line_starts
            .get(line_idx)
            .ok_or_else(|| anyhow!("LSP line {} is outside the document", pos.line))?;
        let raw_end = line_starts
            .get(line_idx + 1)
            .map_or(text.len(), |&next| next.saturating_sub(1));
        let line = text[start..raw_end.max(start)].trim_end_matches('\r');
        let target = pos.character as usize;
        if line.is_ascii() {
            if target <= line.len() {
                return Ok(start + target);
            }
            bail!("Invalid LSP character position: {pos:?}");
        }
        let mut units = 0;
        for (i, c) in line.char_indices() {
            if units == target {
                return Ok(start + i);
            }
            units += self.width(c);
        }
        if units == target {
            Ok(start + line.len())
        } else {
            bail!("Invalid LSP character position: {pos:?}")
        }
    }
    pub(crate) fn offset(self, text: &str, pos: Position) -> Result<usize> {
        let start = if pos.line == 0 {
            0
        } else {
            text.match_indices('\n')
                .nth(pos.line as usize - 1)
                .map(|(i, _)| i + 1)
                .ok_or_else(|| anyhow!("LSP line {} is outside the document", pos.line))?
        };
        let line = text[start..]
            .split('\n')
            .next()
            .unwrap_or("")
            .trim_end_matches('\r');
        let mut units = 0;
        for (i, c) in line.char_indices() {
            if units == pos.character as usize {
                return Ok(start + i);
            }
            units += self.width(c);
        }
        if units == pos.character as usize {
            Ok(start + line.len())
        } else {
            bail!("Invalid LSP character position: {pos:?}")
        }
    }
    pub(crate) fn range_with_starts(
        self,
        text: &str,
        line_starts: &[usize],
        range: lsp_types::Range,
    ) -> Result<Range<usize>> {
        let start = self.offset_with_starts(text, line_starts, range.start)?;
        let end = self.offset_with_starts(text, line_starts, range.end)?;
        if start > end {
            bail!("Reversed LSP range");
        }
        Ok(start..end)
    }
    pub(crate) fn range(self, text: &str, range: lsp_types::Range) -> Result<Range<usize>> {
        let start = self.offset(text, range.start)?;
        let end = self.offset(text, range.end)?;
        if start > end {
            bail!("Reversed LSP range");
        }
        Ok(start..end)
    }
}

pub(crate) fn change_with_starts(
    old: &str,
    old_starts: &[usize],
    new: &str,
    encoding: Encoding,
    incremental: bool,
) -> Result<Value> {
    if !incremental {
        return Ok(json!({"text":new}));
    }
    let (prefix, old_end, new_end) = crate::file_buffer::changed_range(old, new);
    Ok(json!({
        "range": {
            "start": encoding.position_with_starts(old, old_starts, prefix)?,
            "end": encoding.position_with_starts(old, old_starts, old_end)?
        },
        "text": &new[prefix..new_end]
    }))
}

/// Validate every edit before changing anything. Positions refer to the same snapshot.
pub(crate) fn apply_edits(text: &str, edits: &[TextEdit], encoding: Encoding) -> Result<String> {
    let mut edits = edits
        .iter()
        .map(|e| Ok((encoding.range(text, e.range)?, &e.new_text)))
        .collect::<Result<Vec<_>>>()?;
    edits.sort_by_key(|(r, _)| (r.start, r.end));
    for pair in edits.windows(2) {
        if pair[0].0.end > pair[1].0.start || pair[0].0.start == pair[1].0.start {
            bail!("Overlapping LSP edits");
        }
    }
    let mut result = text.to_owned();
    for (range, replacement) in edits.into_iter().rev() {
        result.replace_range(range, replacement);
    }
    Ok(result)
}
