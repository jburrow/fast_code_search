pub mod lazy_file_store;
pub(crate) mod meta;
pub mod persistence;
pub mod pod;
pub mod trigram;

pub use lazy_file_store::{LazyFileStore, LazyMappedFile};
pub use persistence::{
    DirStamp, DirStamps, PersistedFileMetadata, PersistedIndex, PersistedSymbolNames,
};
pub use trigram::{
    extract_trigrams, extract_unique_trigrams, extract_unique_trigrams_lowercase,
    extract_unique_trigrams_lowercase_vec, Trigram, TrigramIndex,
};

// Re-export commonly used persistence types for benchmarks and tests
pub use persistence::{batch_check_files, FileStatus};
