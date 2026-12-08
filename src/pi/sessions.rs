//! Session discovery is file-based: pi's RPC API does not list saved sessions.
//! Actual restoration is left to pi, including migrations and model context.
use std::{
    collections::HashMap,
    env,
    fmt,
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;

use crate::agent::{self, Message, ResumeTarget, SavedSession};

use super::PiMessage;

pub(crate) fn list_sessions(root: &Path) -> Result<Vec<SavedSession>> {
    let root = root
        .canonicalize()
        .context("Cannot resolve the workspace directory")?;
    let directory = session_directory(&root)?;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("Cannot list {}", directory.display()));
        }
    };
    let mut sessions = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "jsonl")
        {
            continue;
        }
        match read_summary(&path, &root) {
            Ok(Some(session)) => sessions.push(session),
            Ok(None) => {}
            Err(error) => eprintln!("rockstar: skipping session {}: {error:#}", path.display()),
        }
    }
    agent::sort_sessions(&mut sessions);
    Ok(sessions)
}

fn session_directory(root: &Path) -> Result<PathBuf> {
    if let Some(path) = env::var_os("PI_CODING_AGENT_SESSION_DIR").filter(|path| !path.is_empty()) {
        return expand_path(Path::new(&path), root);
    }
    let agent_dir = match env::var_os("PI_CODING_AGENT_DIR").filter(|path| !path.is_empty()) {
        Some(path) => expand_path(Path::new(&path), root)?,
        None => home_directory()?.join(".pi/agent"),
    };
    // Like pi's startup settings, project settings override global settings,
    // including an explicit null/empty value restoring the default directory.
    let project = read_settings(&root.join(".pi/settings.json"))?;
    let setting = match project.get("sessionDir") {
        Some(value) => value.clone(),
        None => read_settings(&agent_dir.join("settings.json"))?
            .get("sessionDir")
            .cloned()
            .unwrap_or(Value::Null),
    };
    match setting {
        Value::String(path) if !path.is_empty() => return expand_path(Path::new(&path), root),
        Value::Null | Value::String(_) => {}
        _ => bail!("pi's sessionDir setting must be a path string"),
    }
    let encoded = root
        .to_string_lossy()
        .trim_start_matches('/')
        .replace(['/', '\\', ':'], "-");
    Ok(agent_dir.join("sessions").join(format!("--{encoded}--")))
}

fn home_directory() -> Result<PathBuf> {
    env::home_dir().context("Cannot find the home directory for pi sessions")
}

fn expand_path(path: &Path, root: &Path) -> Result<PathBuf> {
    if let Ok(suffix) = path.strip_prefix("~") {
        return Ok(home_directory()?.join(suffix));
    }
    if let Some(path) = path.to_str().filter(|path| path.starts_with("file://")) {
        return url::Url::parse(path)?
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Invalid session directory URL: {path}"));
    }
    Ok(root.join(path))
}

fn read_settings(path: &Path) -> Result<Value> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .with_context(|| format!("Cannot read pi settings at {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error).with_context(|| format!("Cannot read {}", path.display())),
    }
}

#[derive(Deserialize)]
struct SessionHeader {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    cwd: PathBuf,
    timestamp: Option<String>,
}

fn read_header(reader: &mut impl BufRead, line: &mut String) -> Result<SessionHeader> {
    loop {
        line.clear();
        if reader.read_line(line)? == 0 {
            bail!("Missing pi session header");
        }
        // pi tolerates blank/malformed lines, including a partially written tail.
        let Ok(value) = serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')) else {
            continue;
        };
        let header: SessionHeader =
            serde_json::from_value(value).context("Invalid pi session header")?;
        ensure!(
            header.kind == "session" && !header.id.is_empty(),
            "Invalid pi session header"
        );
        return Ok(header);
    }
}

fn belongs_to(header: &SessionHeader, root: &Path) -> bool {
    agent::path_belongs_to(&header.cwd, root)
}

/// Validate before invoking --session, which otherwise can create a new file
/// when the selected session has disappeared. Its ID also verifies RPC startup.
pub(super) fn validate_session(path: &Path, root: &Path) -> Result<String> {
    let file =
        File::open(path).with_context(|| format!("Cannot open session {}", path.display()))?;
    let mut line = String::new();
    let header = read_header(&mut BufReader::new(file), &mut line)?;
    let root = root.canonicalize()?;
    ensure!(
        belongs_to(&header, &root),
        "The selected session belongs to another workspace"
    );
    Ok(header.id)
}

fn read_summary(path: &Path, root: &Path) -> Result<Option<SavedSession>> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut line = String::new();
    let header = read_header(&mut reader, &mut line)?;
    if !belongs_to(&header, root) {
        return Ok(None);
    }
    let fallback = header
        .timestamp
        .as_deref()
        .and_then(parse_timestamp)
        .unwrap_or(DateTime::<Utc>::from(
            reader.get_ref().metadata()?.modified()?,
        ));
    let mut name = None;
    let mut first_message = None;
    let mut last_activity = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let Ok(entry) = parse_summary_record(&line, first_message.is_none()) else {
            continue;
        };
        match entry.kind.as_deref() {
            Some("session_info") => {
                name = entry
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned);
            }
            Some("message") => {
                let Some(message) = entry.message else {
                    continue;
                };
                let role = message.role.as_deref();
                if !matches!(role, Some("user" | "assistant")) {
                    continue;
                }
                let timestamp = message
                    .timestamp
                    .and_then(DateTime::<Utc>::from_timestamp_millis)
                    .or_else(|| entry.timestamp.as_deref().and_then(parse_timestamp));
                if let Some(timestamp) = timestamp.filter(|time| time.timestamp_millis() > 0) {
                    last_activity = Some(
                        last_activity
                            .map_or(timestamp, |previous: DateTime<Utc>| previous.max(timestamp)),
                    );
                }
                if role == Some("user")
                    && first_message.is_none()
                    && let Some(text) = message.content_text
                    && !text.trim().is_empty()
                {
                    first_message = Some(text);
                }
            }
            _ => {}
        }
    }
    // A first prompt can be a whole document; retain only a useful one-line title.
    let raw_title = name.or(first_message);
    let title = agent::summarize_title(raw_title.as_deref());
    Ok(Some(SavedSession {
        detail: path.display().to_string(),
        target: ResumeTarget::Pi(path.to_path_buf()),
        title,
        updated_at: last_activity.unwrap_or(fallback),
    }))
}

fn parse_timestamp(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

#[derive(Default)]
struct SummaryRecord {
    kind: Option<String>,
    name: Option<String>,
    timestamp: Option<String>,
    message: Option<SummaryMessage>,
}

#[derive(Default)]
struct SummaryMessage {
    role: Option<String>,
    timestamp: Option<i64>,
    content_text: Option<String>,
}

fn parse_summary_record(line: &str, need_user_text: bool) -> serde_json::Result<SummaryRecord> {
    let mut de = serde_json::Deserializer::from_str(line);
    let record = SummaryRecordSeed { need_user_text }.deserialize(&mut de)?;
    de.end()?;
    Ok(record)
}

/// Zero-DOM JSON object scanner that skips ignored fields (such as multi-MB tool
/// payloads and assistant bodies) without heap allocation while preserving
/// field-local type tolerance and last-key-wins semantics.
struct SummaryRecordSeed {
    need_user_text: bool,
}

impl<'de> DeserializeSeed<'de> for SummaryRecordSeed {
    type Value = SummaryRecord;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for SummaryRecordSeed {
    type Value = SummaryRecord;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = SummaryRecord::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "type" => out.kind = map.next_value::<MaybeString>()?.0,
                "name" => out.name = map.next_value::<MaybeString>()?.0,
                "timestamp" => out.timestamp = map.next_value::<MaybeString>()?.0,
                "message" => {
                    let capture = self.need_user_text
                        && out.kind.as_deref().is_none_or(|kind| kind == "message");
                    out.message = map.next_value_seed(MaybeMessageSeed { capture })?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(out)
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(SummaryRecord::default()) }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(SummaryRecord::default()) }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(SummaryRecord::default()) }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(SummaryRecord::default()) }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(SummaryRecord::default()) }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(SummaryRecord::default()) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(SummaryRecord::default())
    }
}

struct MaybeMessageSeed {
    capture: bool,
}

impl<'de> DeserializeSeed<'de> for MaybeMessageSeed {
    type Value = Option<SummaryMessage>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for MaybeMessageSeed {
    type Value = Option<SummaryMessage>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut msg = SummaryMessage::default();
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "role" => msg.role = map.next_value::<MaybeString>()?.0,
                "timestamp" => msg.timestamp = map.next_value::<MaybeI64>()?.0,
                "content" => {
                    let capture_text = self.capture
                        && msg.role.as_deref().is_none_or(|role| role == "user");
                    msg.content_text = map.next_value_seed(MaybeContentSeed {
                        capture: capture_text,
                    })?;
                }
                _ => {
                    let _ = map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(Some(msg))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct MaybeContentSeed {
    capture: bool,
}

impl<'de> DeserializeSeed<'de> for MaybeContentSeed {
    type Value = Option<String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        if !self.capture {
            let _ = IgnoredAny::deserialize(deserializer)?;
            return Ok(None);
        }
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for MaybeContentSeed {
    type Value = Option<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Some(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        Ok(Some(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut out = String::new();
        while let Some(block) = seq.next_element::<MaybeTextBlock>()? {
            if let Some(text) = block.0 {
                out.push_str(&text);
            }
        }
        Ok(Some(out))
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(None)
    }
}

struct MaybeTextBlock(Option<String>);

impl<'de> Deserialize<'de> for MaybeTextBlock {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BlockVisitor;
        impl<'de> Visitor<'de> for BlockVisitor {
            type Value = MaybeTextBlock;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut kind = None;
                let mut text = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "type" => kind = map.next_value::<MaybeString>()?.0,
                        "text" => text = map.next_value::<MaybeString>()?.0,
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(MaybeTextBlock(if kind.as_deref() == Some("text") {
                    text
                } else {
                    None
                }))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(MaybeTextBlock(None)) }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(MaybeTextBlock(None)) }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(MaybeTextBlock(None)) }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(MaybeTextBlock(None)) }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(MaybeTextBlock(None)) }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(MaybeTextBlock(None)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeTextBlock(None))
            }
        }
        deserializer.deserialize_any(BlockVisitor)
    }
}

struct MaybeString(Option<String>);

impl<'de> Deserialize<'de> for MaybeString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrVisitor;
        impl<'de> Visitor<'de> for StrVisitor {
            type Value = MaybeString;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(MaybeString(Some(v.to_owned())))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(MaybeString(Some(v)))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(MaybeString(None)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeString(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MaybeString(None))
            }
        }
        deserializer.deserialize_any(StrVisitor)
    }
}

struct MaybeI64(Option<i64>);

impl<'de> Deserialize<'de> for MaybeI64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IntVisitor;
        impl<'de> Visitor<'de> for IntVisitor {
            type Value = MaybeI64;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(MaybeI64(Some(v)))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(MaybeI64(i64::try_from(v).ok()))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(MaybeI64(None)) }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(MaybeI64(None)) }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(MaybeI64(None)) }
            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> { Ok(MaybeI64(None)) }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeI64(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MaybeI64(None))
            }
        }
        deserializer.deserialize_any(IntVisitor)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SessionEntries {
    entries: Vec<SessionEntry>,
    leaf_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionEntry {
    id: String,
    parent_id: Option<String>,
    #[serde(flatten)]
    content: EntryContent,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EntryContent {
    Message {
        message: PiMessage,
    },
    #[serde(other)]
    Other,
}

impl SessionEntries {
    /// Reconstruct the displayed branch, not the compacted model context and
    /// not append order (which also contains abandoned branches).
    pub(super) fn into_messages(self) -> Result<Vec<Message>> {
        let by_id: HashMap<_, _> = self
            .entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        ensure!(
            by_id.len() == self.entries.len(),
            "pi returned duplicate session entry IDs"
        );
        let mut branch = Vec::new();
        let mut current = self.leaf_id.as_deref();
        while let Some(id) = current {
            ensure!(
                branch.len() < self.entries.len(),
                "pi returned a cyclic session branch"
            );
            let entry = by_id
                .get(id)
                .with_context(|| format!("Missing pi session entry: {id}"))?;
            branch.push(*entry);
            current = entry.parent_id.as_deref();
        }
        Ok(branch
            .into_iter()
            .rev()
            .filter_map(|entry| match &entry.content {
                EntryContent::Message { message } => message.display_message(),
                EntryContent::Other => None,
            })
            .collect())
    }
}
