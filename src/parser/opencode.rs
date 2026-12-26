use crate::session::{Message, Role, Session, SessionSource};
use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde::{de::DeserializeOwned, Deserialize};
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use super::{join_consecutive_messages, SessionParser};

/// OpenCode session metadata from session/<project_id>/ses_*.json
#[derive(Debug, Deserialize)]
struct OpenCodeSession {
    id: String,
    #[serde(rename = "projectID")]
    #[allow(dead_code)]
    project_id: Option<String>,
    directory: Option<String>,
    #[allow(dead_code)]
    title: Option<String>,
    time: Option<TimeInfo>,
}

/// OpenCode message metadata from message/ses_*/msg_*.json
#[derive(Debug, Deserialize)]
struct OpenCodeMessage {
    id: String,
    #[serde(rename = "sessionID")]
    #[allow(dead_code)]
    session_id: String,
    role: String,
    time: Option<TimeInfo>,
    #[serde(rename = "parentID")]
    #[allow(dead_code)]
    parent_id: Option<String>,
    path: Option<PathInfo>,
}

/// Time information with millisecond timestamps
#[derive(Debug, Deserialize)]
struct TimeInfo {
    created: i64,
    #[allow(dead_code)]
    updated: Option<i64>,
}

/// Path information from assistant messages
#[derive(Debug, Deserialize)]
struct PathInfo {
    cwd: Option<String>,
    #[allow(dead_code)]
    root: Option<String>,
}

/// OpenCode part (content) from part/msg_*/prt_*.json
#[derive(Debug, Deserialize)]
struct OpenCodePart {
    #[allow(dead_code)]
    id: String,
    #[serde(rename = "type")]
    part_type: String,
    text: Option<String>,
}

pub struct OpenCodeParser;

// Only tracked reads (index and cached previews) require a complete snapshot.
// Direct reads and resume should still work with a damaged sibling file.
type Observer<'a> = Option<&'a mut dyn FnMut(&Path) -> Result<()>>;

impl SessionParser for OpenCodeParser {
    fn can_parse(path: &Path) -> bool {
        // OpenCode sessions are in ~/.local/share/opencode/storage/session/
        path.extension().is_some_and(|ext| ext == "json")
            && path
                .ancestors()
                .any(|dir| dir.ends_with(".local/share/opencode/storage/session"))
    }

    fn parse_file(path: &Path) -> Result<Session> {
        Self::parse_tracked(path, None)
    }
}

impl OpenCodeParser {
    pub(crate) fn parse_tracked(path: &Path, mut observe: Observer<'_>) -> Result<Session> {
        // 1. Read session JSON
        let file = File::open(path).context("Failed to open session file")?;
        let reader = BufReader::new(file);
        let session: OpenCodeSession =
            serde_json::from_reader(reader).context("Failed to parse session JSON")?;

        // 2. Get storage root (go up from session/<project>/ses_*.json to storage/)
        let storage_root = get_storage_root(path).context("Failed to get storage root")?;

        // 3. Find and read all messages for this session
        let message_dir = storage_root.join("message").join(&session.id);
        let mut messages: Vec<Message> = Vec::new();
        let mut latest_timestamp: Option<DateTime<Utc>> = None;
        let mut cwd: Option<String> = session.directory.clone();

        let mut entries: Vec<OpenCodeMessage> = read_json_files(&message_dir, &mut observe)?;
        entries.sort_by_key(|msg| msg.time.as_ref().map_or(0, |t| t.created));
        for msg in entries {
            // Get timestamp
            let timestamp = msg
                .time
                .as_ref()
                .map(|t| millis_to_datetime(t.created))
                .unwrap_or_else(Utc::now);

            // Update latest timestamp
            if latest_timestamp.is_none() || timestamp > latest_timestamp.unwrap() {
                latest_timestamp = Some(timestamp);
            }

            // Get cwd from message path info if available
            if cwd.is_none() {
                if let Some(path_info) = &msg.path {
                    cwd = path_info.cwd.clone();
                }
            }

            // Determine role
            let role = match msg.role.as_str() {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => continue, // Skip unknown roles
            };

            // Read parts for this message
            let content = read_message_parts(&storage_root, &msg.id, &mut observe)?;
            if !content.is_empty() {
                messages.push(Message {
                    role,
                    content,
                    timestamp,
                });
            }
        }

        Ok(Session {
            id: session.id,
            source: SessionSource::OpenCode,
            file_path: path.to_path_buf(),
            cwd: cwd.unwrap_or_else(|| ".".to_string()),
            git_branch: None, // OpenCode doesn't store git branch in session metadata
            timestamp: latest_timestamp.unwrap_or_else(|| {
                session
                    .time
                    .as_ref()
                    .map(|t| millis_to_datetime(t.created))
                    .unwrap_or_else(Utc::now)
            }),
            messages: join_consecutive_messages(messages),
        })
    }
}

/// Get the storage root directory from a session file path
/// Path: storage/session/<project_id>/ses_*.json
/// Returns: storage/
fn get_storage_root(session_path: &Path) -> Option<PathBuf> {
    session_path
        .parent()? // ses_*.json -> <project_id>/
        .parent()? // <project_id> -> session/
        .parent() // session -> storage/
        .map(|p| p.to_path_buf())
}

/// Convert milliseconds timestamp to DateTime<Utc>
fn millis_to_datetime(millis: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(millis)
        .single()
        .unwrap_or_else(Utc::now)
}

/// Observe directories too: new children (including the first) invalidate a snapshot.
fn read_json_files<T: DeserializeOwned>(dir: &Path, observe: &mut Observer<'_>) -> Result<Vec<T>> {
    if let Some(observe) = observe {
        observe(dir)?;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if observe.is_none() || e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new())
        }
        Err(e) => return Err(e.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(_) if observe.is_none() => continue,
            Err(e) => return Err(e.into()),
        };
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    // Part IDs are sortable. Don't silently index a partial read on I/O errors.
    paths.sort();
    let read = |path: &Path| -> Result<T> {
        Ok(serde_json::from_reader(BufReader::new(File::open(path)?))?)
    };
    let mut values = Vec::with_capacity(paths.len());
    for path in paths {
        if let Some(observe) = observe {
            observe(&path)?;
            values.push(read(&path)?);
        } else if let Ok(value) = read(&path) {
            values.push(value);
        }
    }
    Ok(values)
}

fn read_message_parts(
    storage_root: &Path,
    message_id: &str,
    observe: &mut Observer<'_>,
) -> Result<String> {
    let parts: Vec<OpenCodePart> =
        read_json_files(&storage_root.join("part").join(message_id), observe)?;
    let texts: Vec<_> = parts
        .into_iter()
        .filter(|part| part.part_type == "text")
        .filter_map(|part| part.text)
        .filter(|text| !text.is_empty())
        .collect();
    Ok(texts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_can_parse_opencode_path() {
        assert!(OpenCodeParser::can_parse(Path::new(
            "/home/user/.local/share/opencode/storage/session/project123/ses_abc.json"
        )));
        assert!(!OpenCodeParser::can_parse(Path::new(
            "/home/user/.claude/projects/foo/session.jsonl"
        )));
        assert!(!OpenCodeParser::can_parse(Path::new(
            "/home/user/.codex/sessions/session.jsonl"
        )));
    }

    #[test]
    fn test_millis_to_datetime() {
        let dt = millis_to_datetime(1763499168814);
        assert!(dt.timestamp_millis() == 1763499168814);
    }

    #[test]
    fn test_get_storage_root() {
        let path = Path::new("/home/user/.local/share/opencode/storage/session/proj/ses_123.json");
        let root = get_storage_root(path);
        assert_eq!(
            root,
            Some(PathBuf::from("/home/user/.local/share/opencode/storage"))
        );
    }
}
