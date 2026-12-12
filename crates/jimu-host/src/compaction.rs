//! Re-exports the optional post-compaction workspace file restorer from `jimu-kit`.

pub use jimu_kit::{
    POST_COMPACT_FILES_CONTEXT_NAME, POST_COMPACT_FILES_MAX_POOL_TOKENS, POST_COMPACT_MAX_FILES,
    POST_COMPACT_SINGLE_FILE_MAX_TOKENS, WorkspaceFileRestorer,
};
