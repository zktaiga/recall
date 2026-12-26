use crate::parser::{self, OpenCodeParser, SessionParser};
use crate::session::Session;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Tracks which files have been indexed and their modification times
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct IndexState {
    pub indexed_files: HashMap<PathBuf, FileState>,
    pub version: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileState {
    pub mtime: u64,
    pub size: u64,
    // Legacy records have second precision only. Refresh them once, in place.
    #[serde(default)]
    nanos: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dependencies: Vec<(PathBuf, Option<Stamp>)>,
}

type Stamp = (Duration, u64);

fn stamp(path: &Path) -> Result<Option<Stamp>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let modified = metadata
        .modified()?
        .duration_since(SystemTime::UNIX_EPOCH)?;
    Ok(Some((modified, metadata.len())))
}

impl FileState {
    fn new((mtime, size): Stamp) -> Self {
        Self {
            mtime: mtime.as_secs(),
            size,
            nanos: Some(mtime.subsec_nanos()),
            dependencies: Vec::new(),
        }
    }

    fn matches(&self, (mtime, size): Stamp) -> bool {
        self.size == size
            && self.mtime == mtime.as_secs()
            && self.nanos == Some(mtime.subsec_nanos())
            && self
                .dependencies
                .iter()
                .all(|(path, version)| matches!(stamp(path), Ok(current) if current == *version))
    }

    pub(crate) fn is_current(&self, path: &Path) -> bool {
        matches!(stamp(path), Ok(Some(current)) if self.matches(current))
    }

    /// Check both sides of the read. Never checkpoint a newer version than we parsed.
    pub(crate) fn parse(path: &Path) -> Result<(Self, Session)> {
        let mut version = Self::new(stamp(path)?.context("Session disappeared")?);
        let session = if OpenCodeParser::can_parse(path) {
            OpenCodeParser::parse_tracked(
                path,
                Some(&mut |child| {
                    version.dependencies.push((child.to_owned(), stamp(child)?));
                    Ok(())
                }),
            )?
        } else {
            parser::parse_session_file(path)?
        };
        anyhow::ensure!(version.is_current(path), "Session changed while reading");
        Ok((version, session))
    }
}

impl IndexState {
    const CURRENT_VERSION: u32 = 1;

    /// Load state from disk or create new
    pub fn load(state_path: &Path) -> Result<Self> {
        if state_path.exists() {
            let content =
                std::fs::read_to_string(state_path).context("Failed to read state file")?;
            let state: Self =
                serde_json::from_str(&content).context("Failed to parse state file")?;
            Ok(state)
        } else {
            Ok(Self {
                indexed_files: HashMap::new(),
                version: Self::CURRENT_VERSION,
            })
        }
    }

    /// Save state to disk
    pub fn save(&self, state_path: &Path) -> Result<()> {
        if let Some(parent) = state_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string(self).context("Failed to serialize state")?;
        std::fs::write(state_path, content).context("Failed to write state file")?;
        Ok(())
    }

    pub fn needs_reindex(&self, path: &Path) -> bool {
        self.changed_at(path).is_some()
    }

    /// Return the ordering key while checking freshness, without a second stat.
    pub(super) fn changed_at(&self, path: &Path) -> Option<Duration> {
        let current = match stamp(path) {
            Ok(current) => current?,
            // Retry inaccessible files and count them as skipped, not fresh.
            Err(_) => return Some(Duration::ZERO),
        };
        if self
            .indexed_files
            .get(path)
            .is_some_and(|old| old.matches(current))
        {
            return None;
        }
        Some(current.0)
    }

    /// For callers that explicitly initialize state without a writer.
    pub fn mark_indexed(&mut self, path: &Path) {
        let version = if OpenCodeParser::can_parse(path) {
            FileState::parse(path).ok().map(|(version, _)| version)
        } else {
            stamp(path).ok().flatten().map(FileState::new)
        };
        if let Some(version) = version {
            self.indexed_files.insert(path.to_owned(), version);
        }
    }

    /// Remove a file from the index state
    pub fn remove(&mut self, path: &Path) {
        self.indexed_files.remove(path);
    }
}
