//! Shared indexing logic for both background (TUI) and synchronous (CLI) modes

use super::state::{FileState, IndexState};
use super::SessionIndex;
use crate::parser;
use anyhow::Result;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tantivy::IndexWriter;

/// Progress information during indexing
pub struct IndexProgress {
    pub indexed: usize,
    pub total: usize,
}

/// Callback for reporting indexing progress
pub type ProgressCallback = Box<dyn FnMut(IndexProgress) + Send>;

/// Callback for notifying that the index should be reloaded
pub type ReloadCallback = Box<dyn FnMut() + Send>;

/// Discovers session files and sorts them by modification time (most recent first)
pub fn discover_and_sort_files() -> Vec<PathBuf> {
    let mut files = parser::discover_session_files();
    files.sort_by_cached_key(|path| {
        Reverse(std::fs::metadata(path).and_then(|m| m.modified()).ok())
    });
    files
}

/// Shared refresh plan. Only the TUI needs newest-first incremental results.
pub(crate) struct Changes {
    pub updated: Vec<PathBuf>,
    // Each candidate retains the source root whose scan was complete.
    pub removed: Vec<(PathBuf, PathBuf)>,
}

impl Changes {
    pub fn scan(state: &IndexState, home: Option<&Path>, newest_first: bool) -> Self {
        let scan = parser::discover_in(home);
        let seen: HashSet<_> = scan.files.iter().collect();
        let removed = state
            .indexed_files
            .keys()
            .filter(|path| !seen.contains(*path))
            .filter_map(|path| {
                let root = scan
                    .complete_roots
                    .iter()
                    .find(|root| path.starts_with(root))?;
                Some((path.clone(), root.clone()))
            })
            .collect();

        let mut changed: Vec<_> = scan
            .files
            .into_iter()
            .filter_map(|path| state.changed_at(&path).map(|time| (Reverse(time), path)))
            .collect();
        if newest_first {
            changed.sort_by_key(|(time, _)| *time);
        }
        Self {
            updated: changed.into_iter().map(|(_, path)| path).collect(),
            removed,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.updated.is_empty() && self.removed.is_empty()
    }

    pub fn apply(
        &mut self,
        index: &SessionIndex,
        state: &mut IndexState,
        state_path: &Path,
        on_progress: Option<ProgressCallback>,
        on_reload: Option<ReloadCallback>,
    ) -> Result<usize> {
        if self.is_empty() {
            return Ok(0);
        }
        let mut writer = index.writer()?;
        // A different refresh may have committed between our scan and this
        // lock. Never overwrite its checkpoint with the pre-scan snapshot.
        *state = IndexState::load(state_path)?;
        // Confirm only after obtaining the writer: a source may have gone
        // offline, or the file may have been recreated since discovery.
        self.removed.retain(|(path, root)| {
            state.indexed_files.contains_key(path)
                && root.is_dir()
                && matches!(path.try_exists(), Ok(false))
        });
        if self.is_empty() {
            return Ok(0);
        }
        if !self.removed.is_empty() {
            commit_batch(&mut writer, |writer| {
                for (path, _) in &self.removed {
                    index.delete_session(writer, path);
                }
                Ok(())
            })?;
            for (path, _) in &self.removed {
                state.remove(path);
            }
        }
        let result = index_files(
            index,
            &mut writer,
            state,
            &self.updated,
            on_progress,
            on_reload,
        );
        // A later batch can fail after earlier batches have committed.
        state.save(state_path)?;
        result
    }
}

fn commit_batch(
    writer: &mut IndexWriter,
    write: impl FnOnce(&mut IndexWriter) -> Result<()>,
) -> Result<()> {
    let result = write(writer).and_then(|()| writer.commit().map_err(anyhow::Error::from));
    if let Err(error) = result {
        writer.rollback()?;
        return Err(error);
    }
    Ok(())
}

/// Return successful replacements, not the number of files attempted.
pub fn index_files(
    index: &SessionIndex,
    writer: &mut IndexWriter,
    state: &mut IndexState,
    files: &[PathBuf],
    mut on_progress: Option<ProgressCallback>,
    mut on_reload: Option<ReloadCallback>,
) -> Result<usize> {
    let mut indexed = 0;
    let mut attempted = 0_usize;
    for batch in files.chunks(200) {
        let mut pending = Vec::new();
        commit_batch(writer, |writer| {
            for path in batch {
                // An unreadable or moving file keeps its last good documents and
                // version. A successfully parsed empty session does replace them.
                if let Ok((version, session)) = FileState::parse(path) {
                    index.delete_session(writer, path);
                    index.index_session(writer, &session)?;
                    pending.push((path.clone(), version));
                }
                attempted += 1;
                if attempted.is_multiple_of(50) || attempted == files.len() {
                    if let Some(callback) = &mut on_progress {
                        callback(IndexProgress {
                            indexed: attempted,
                            total: files.len(),
                        });
                    }
                }
            }
            Ok(())
        })?;
        indexed += pending.len();
        state.indexed_files.extend(pending);
        if batch.len() == 200 {
            if let Some(callback) = &mut on_reload {
                callback();
            }
        }
    }
    Ok(indexed)
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use crate::app::PreviewCache;
    use std::fs;
    use std::time::{Duration, SystemTime};

    const FIRST: &str = r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"oldmarker"}]}}"#;

    fn fixture(home: &Path) -> PathBuf {
        let root = home.join(".factory/sessions");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("synthetic.jsonl");
        fs::write(&file, FIRST).unwrap();
        file
    }

    #[test]
    fn retry_failed_replacements_and_commit_deletion_only() -> Result<()> {
        let home = tempfile::tempdir()?;
        let file = fixture(home.path());
        let index = SessionIndex::open_or_create(&home.path().join("index"))?;
        let checkpoint = home.path().join("state.json");
        let refresh = || -> Result<usize> {
            let mut state = IndexState::load(&checkpoint)?;
            let mut changes = Changes::scan(&state, Some(home.path()), false);
            let count = changes.apply(&index, &mut state, &checkpoint, None, None)?;
            index.reload()?;
            Ok(count)
        };
        assert_eq!(refresh()?, 1);
        assert_eq!(refresh()?, 0);
        fs::write(&file, [0xff])?; // invalid UTF-8 produces a read error
        assert_eq!(refresh()?, 0);
        assert_eq!(index.search("oldmarker", 1)?.len(), 1);
        assert!(IndexState::load(&checkpoint)?.needs_reindex(&file));

        fs::write(&file, FIRST.replace("oldmarker", "replacement"))?;
        let (_, replacement) = FileState::parse(&file)?;
        {
            let mut writer = index.writer()?;
            let failed = commit_batch(&mut writer, |writer| {
                index.delete_session(writer, &file);
                index.index_session(writer, &replacement)?;
                anyhow::bail!("injected error on the next document")
            });
            assert!(failed.is_err());
            writer.commit()?; // no partial replacement left in the writer
        }
        index.reload()?;
        assert_eq!(index.search("oldmarker", 1)?.len(), 1);
        assert!(index.search("replacement", 1)?.is_empty());
        assert_eq!(refresh()?, 1);
        assert!(index.search("oldmarker", 1)?.is_empty());
        assert_eq!(index.search("replacement", 1)?.len(), 1);

        let root = file.parent().unwrap();
        let unavailable = home.path().join("offline");
        fs::remove_file(&file)?;
        let mut state = IndexState::load(&checkpoint)?;
        let mut pending = Changes::scan(&state, Some(home.path()), true);
        assert_eq!(pending.removed.len(), 1);
        fs::rename(root, &unavailable)?;
        pending.apply(&index, &mut state, &checkpoint, None, None)?;
        assert!(pending.removed.is_empty());
        assert_eq!(refresh()?, 0);
        assert_eq!(index.search("replacement", 1)?.len(), 1);
        fs::rename(unavailable, root)?;

        // A stale deletion-only plan must not drop a later writer's checkpoint.
        let mut stale = Changes::scan(&state, Some(home.path()), false);
        assert_eq!(stale.removed.len(), 1);
        let sibling = root.join("sibling.jsonl");
        fs::write(&sibling, FIRST)?;
        assert_eq!(refresh()?, 1);
        stale.apply(&index, &mut state, &checkpoint, None, None)?;
        assert!(stale.removed.is_empty());
        assert!(state.indexed_files.contains_key(&sibling));
        fs::remove_file(sibling)?;
        assert_eq!(refresh()?, 0);
        assert!(index.search("oldmarker", 1)?.is_empty());
        assert!(index.search("replacement", 1)?.is_empty());
        assert!(IndexState::load(&checkpoint)?.indexed_files.is_empty());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn incomplete_walk_does_not_prune_missing_files() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().join(".claude/projects");
        fs::create_dir_all(root.join("project"))?;
        let file = root.join("project/example.jsonl");
        fs::write(&file, "")?;
        let mut state = IndexState::default();
        state.mark_indexed(&file);
        fs::remove_file(&file)?;
        let link = root.join("unavailable");
        std::os::unix::fs::symlink(home.path().join("missing"), &link)?;
        assert!(Changes::scan(&state, Some(home.path()), false).is_empty());
        fs::remove_file(link)?;
        let changes = Changes::scan(&state, Some(home.path()), false);
        assert_eq!(changes.removed, [(file, root)]);
        Ok(())
    }

    #[test]
    fn same_second_rewrite_and_append_do_not_advance_the_snapshot() -> Result<()> {
        let home = tempfile::tempdir()?;
        let file = fixture(home.path());
        let set_time = |millis: u64| {
            fs::OpenOptions::new()
                .write(true)
                .open(&file)?
                .set_modified(
                    SystemTime::UNIX_EPOCH + Duration::from_millis(1_700_000_000_000 + millis),
                )
        };
        set_time(100)?;
        let (before, _) = FileState::parse(&file)?;
        let legacy: FileState = serde_json::from_str(&format!(
            r#"{{"mtime":{},"size":{}}}"#,
            before.mtime, before.size
        ))?;
        assert!(!legacy.is_current(&file));
        fs::write(&file, FIRST.replace("oldmarker", "newmarker"))?;
        set_time(800)?;
        assert!(!before.is_current(&file));
        let (parsed, _) = FileState::parse(&file)?;
        fs::write(&file, format!("{FIRST}\n{FIRST}"))?;
        let mut state = IndexState::default();
        state.indexed_files.insert(file.clone(), parsed);
        assert!(state.needs_reindex(&file));
        Ok(())
    }

    #[test]
    fn preview_parses_once_until_selection_or_version_changes() -> Result<()> {
        let home = tempfile::tempdir()?;
        let file = fixture(home.path());
        let other = file.with_file_name("another.jsonl");
        fs::copy(&file, &other)?;
        // Alternating roles keep the parser from coalescing adjacent messages.
        let assistant = FIRST.replace("\"user\"", "\"assistant\"");
        fs::write(&file, format!("{FIRST}\n{assistant}\n").repeat(50))?;
        let mut preview = PreviewCache::default();
        let mut loads = 0;
        for _ in 0..100 {
            let uncached = parser::parse_session_file(&file)?;
            assert_eq!(uncached.messages.len(), 100);
            let session = preview
                .get_or_load(&file, |path| {
                    loads += 1;
                    FileState::parse(path)
                })
                .unwrap();
            assert_eq!(session.messages.len(), uncached.messages.len());
            for (cached, direct) in session.messages.iter().zip(&uncached.messages) {
                assert_eq!(cached.role, direct.role);
                assert_eq!(cached.content, direct.content);
            }
        }
        assert_eq!(loads, 1);
        for path in [&other, &file] {
            let session = preview.get_or_load(path, FileState::parse).unwrap();
            assert_eq!(session.file_path, *path);
        }
        fs::write(&file, format!("{FIRST}\n{FIRST}"))?;
        let session = preview.get_or_load(&file, FileState::parse).unwrap();
        assert_eq!(session.messages[0].content, "oldmarker\n\noldmarker");
        fs::remove_file(&file)?;
        assert!(preview.get_or_load(&file, FileState::parse).is_none());
        Ok(())
    }

    #[test]
    fn opencode_tracks_new_directories_and_part_only_edits() -> Result<()> {
        let home = tempfile::tempdir()?;
        let storage = home.path().join(".local/share/opencode/storage");
        let file = home
            .path()
            .join(".local/share/opencode/storage/session/project/ses_demo.json");
        let message = storage.join("message/ses_demo/msg_demo.json");
        let part = storage.join("part/msg_demo/prt_demo.json");
        fs::create_dir_all(file.parent().unwrap())?;
        fs::write(&file, r#"{"id":"ses_demo"}"#)?;
        let (empty, _) = FileState::parse(&file)?;
        fs::create_dir_all(message.parent().unwrap())?;
        fs::write(
            &message,
            r#"{"id":"msg_demo","sessionID":"ses_demo","role":"user"}"#,
        )?;
        fs::create_dir_all(part.parent().unwrap())?;
        fs::write(&part, r#"{"type":"text","id":"prt_demo","text":"first"}"#)?;
        assert!(!empty.is_current(&file));
        let (before, session) = FileState::parse(&file)?;
        assert_eq!(session.messages[0].content, "first");
        let saved: FileState = serde_json::from_slice(&serde_json::to_vec(&before)?)?;
        assert!(saved.is_current(&file));
        fs::write(&part, r#"{"type":"text","id":"prt_demo","text":"revised"}"#)?;
        assert!(!saved.is_current(&file));
        assert_eq!(FileState::parse(&file)?.1.messages[0].content, "revised");
        fs::write(part.with_file_name("prt_incomplete.json"), "{")?;
        assert!(FileState::parse(&file).is_err());
        let readable = parser::parse_session_file(&file)?;
        assert_eq!(readable.messages[0].content, "revised");
        Ok(())
    }
}
