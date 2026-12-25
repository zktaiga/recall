//! Synchronous indexing for CLI mode

use super::indexer::{Changes, IndexProgress};
use super::schema::default_index_path;
use super::state::IndexState;
use super::SessionIndex;
use anyhow::Result;
use std::io::Write;

/// Ensure index is up-to-date before running CLI queries.
/// Discovers new/modified session files and indexes them synchronously.
/// Progress is printed to stderr.
pub fn ensure_index_fresh(index: &SessionIndex) -> Result<()> {
    // state.json lives alongside the index directory
    let index_path = default_index_path();
    let state_path = index_path
        .parent()
        .map(|p| p.join("state.json"))
        .unwrap_or_else(|| index_path.join("state.json"));

    let mut state = IndexState::load(&state_path)?;

    let mut changes = Changes::scan(&state, crate::parser::session_home().as_deref(), false);
    if changes.is_empty() {
        return Ok(());
    }
    let total = changes.updated.len();

    // Progress callback prints to stderr
    let on_progress = Box::new(|p: IndexProgress| {
        eprint!("\rIndexing {}/{}...", p.indexed, p.total);
        let _ = std::io::stderr().flush();
    });

    let indexed = changes.apply(index, &mut state, &state_path, Some(on_progress), None)?;
    eprintln!(
        "\rIndexed {} session{}; skipped {}; removed {}.    ",
        indexed,
        if indexed == 1 { "" } else { "s" },
        total - indexed,
        changes.removed.len(),
    );

    // Reload index to see new data
    index.reload()?;

    Ok(())
}
