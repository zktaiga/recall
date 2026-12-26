mod indexer;
mod schema;
mod state;
mod sync;

pub(crate) use indexer::Changes;
pub use indexer::{discover_and_sort_files, index_files, IndexProgress};
pub use schema::SessionIndex;
pub(crate) use state::FileState;
pub use state::IndexState;
pub use sync::ensure_index_fresh;
