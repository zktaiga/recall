mod claude;
mod codex;
mod factory;
mod opencode;

pub use claude::ClaudeParser;
pub use codex::CodexParser;
pub use factory::FactoryParser;
pub use opencode::OpenCodeParser;

use crate::session::{Message, Session};
use anyhow::Result;
use std::path::{Path, PathBuf};

/// Join consecutive messages from the same role into single messages.
/// Uses the latest timestamp when joining.
pub fn join_consecutive_messages(messages: Vec<Message>) -> Vec<Message> {
    messages.into_iter().fold(Vec::new(), |mut acc, msg| {
        if let Some(last) = acc.last_mut() {
            if last.role == msg.role {
                last.content.push_str("\n\n");
                last.content.push_str(&msg.content);
                last.timestamp = msg.timestamp; // use latest
                return acc;
            }
        }
        acc.push(msg);
        acc
    })
}

/// Trait for parsing session files
pub trait SessionParser {
    /// Parse a session file into a Session
    fn parse_file(path: &Path) -> Result<Session>;

    /// Check if this parser can handle the given file
    fn can_parse(path: &Path) -> bool;
}

/// Resolve this before starting a worker: the caller may change its environment.
pub(crate) fn session_home() -> Option<PathBuf> {
    std::env::var_os("RECALL_HOME_OVERRIDE")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

pub fn discover_session_files() -> Vec<PathBuf> {
    discover_in(session_home().as_deref()).files
}

#[derive(Default)]
pub(crate) struct Discovery {
    pub files: Vec<PathBuf>,
    /// A missing or partially unreadable source is not evidence of deletion.
    pub complete_roots: Vec<PathBuf>,
}

pub(crate) fn discover_in(home: Option<&Path>) -> Discovery {
    let mut scan = Discovery::default();
    let Some(home) = home else { return scan };
    for subdir in [
        ".claude/projects",
        ".codex/sessions",
        ".factory/sessions",
        ".local/share/opencode/storage/session",
    ] {
        let root = home.join(subdir);
        if !root.is_dir() {
            continue;
        }
        let claude = subdir == ".claude/projects";
        let opencode = subdir.starts_with(".local/");
        let mut walk = walkdir::WalkDir::new(&root).min_depth(1);
        if claude {
            // Claude projects may be symlinks. Do not recurse into subagents.
            walk = walk.min_depth(2).max_depth(2).follow_links(true);
        }
        let mut complete = true;
        for entry in walk {
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            if entry.file_type().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            let matches = if opencode {
                name.starts_with("ses_") && name.ends_with(".json")
            } else {
                name.ends_with(".jsonl") && !(claude && name.starts_with("agent-"))
            };
            if matches {
                scan.files.push(entry.into_path());
            }
        }
        if complete {
            scan.complete_roots.push(root);
        }
    }
    scan
}

/// Parse a session file, auto-detecting the format
pub fn parse_session_file(path: &Path) -> Result<Session> {
    if ClaudeParser::can_parse(path) {
        ClaudeParser::parse_file(path)
    } else if CodexParser::can_parse(path) {
        CodexParser::parse_file(path)
    } else if FactoryParser::can_parse(path) {
        FactoryParser::parse_file(path)
    } else if OpenCodeParser::can_parse(path) {
        OpenCodeParser::parse_file(path)
    } else {
        anyhow::bail!("Unknown session file format: {:?}", path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Role;
    use chrono::Utc;

    #[test]
    fn test_join_consecutive_messages_different_roles() {
        let now = Utc::now();
        let messages = vec![
            Message { role: Role::User, content: "Hello".to_string(), timestamp: now },
            Message { role: Role::Assistant, content: "Hi".to_string(), timestamp: now },
            Message { role: Role::User, content: "Bye".to_string(), timestamp: now },
        ];
        let joined = join_consecutive_messages(messages);
        assert_eq!(joined.len(), 3);
    }

    #[test]
    fn test_join_consecutive_messages_same_role() {
        let t1 = Utc::now();
        let t2 = t1 + chrono::Duration::seconds(10);
        let messages = vec![
            Message { role: Role::User, content: "Part 1".to_string(), timestamp: t1 },
            Message { role: Role::User, content: "Part 2".to_string(), timestamp: t2 },
            Message { role: Role::Assistant, content: "Response".to_string(), timestamp: t2 },
        ];
        let joined = join_consecutive_messages(messages);
        assert_eq!(joined.len(), 2);
        assert_eq!(joined[0].content, "Part 1\n\nPart 2");
        assert_eq!(joined[0].timestamp, t2); // Uses latest timestamp
        assert_eq!(joined[1].content, "Response");
    }

    #[test]
    fn test_join_consecutive_messages_multiple_same_role() {
        let now = Utc::now();
        let messages = vec![
            Message { role: Role::Assistant, content: "A".to_string(), timestamp: now },
            Message { role: Role::Assistant, content: "B".to_string(), timestamp: now },
            Message { role: Role::Assistant, content: "C".to_string(), timestamp: now },
        ];
        let joined = join_consecutive_messages(messages);
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].content, "A\n\nB\n\nC");
    }
}
