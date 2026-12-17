//! Centralized error type for `usine-core`.
//!
//! Every fallible operation in the core returns [`Result`]. The UI converts
//! these into user-facing toasts — the core itself never panics across its
//! public boundary.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    // Boxed: `native_db`'s error is ~176 bytes and would otherwise bloat every
    // `Result<T, CoreError>` in the crate (clippy::result_large_err).
    // native_db's own text is just the variant name ("Redb transaction
    // error"); the real cause (e.g. "No space left on device") lives in its
    // source chain, so the message appends that chain.
    #[error("database error: {}", source_chain(.0))]
    Db(Box<native_db::db_type::Error>),

    /// The database handle was closed for recovery and reopening it failed.
    #[error("database unavailable (reopen failed): {0}")]
    DbUnavailable(String),

    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("git error: {0}")]
    Git(#[from] git2::Error),

    #[error("provider error: {0}")]
    Provider(String),

    #[error("forge error: {0}")]
    Forge(String),

    #[error("illegal transition: {0}")]
    IllegalTransition(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("{0}")]
    Other(String),
}

impl From<native_db::db_type::Error> for CoreError {
    fn from(e: native_db::db_type::Error) -> Self {
        CoreError::Db(Box::new(e))
    }
}

/// `err` followed by each distinct `source()` message, joined by ": ".
fn source_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut cur = err.source();
    while let Some(e) = cur {
        let msg = e.to_string();
        if !out.ends_with(&msg) {
            out.push_str(": ");
            out.push_str(&msg);
        }
        cur = e.source();
    }
    out
}

fn storage_is_io(e: &redb::StorageError) -> bool {
    matches!(
        e,
        redb::StorageError::Io(_) | redb::StorageError::PreviousIo
    )
}

pub type Result<T> = std::result::Result<T, CoreError>;

impl CoreError {
    pub fn provider(msg: impl Into<String>) -> Self {
        CoreError::Provider(msg.into())
    }
    pub fn forge(msg: impl Into<String>) -> Self {
        CoreError::Forge(msg.into())
    }
    pub fn other(msg: impl Into<String>) -> Self {
        CoreError::Other(msg.into())
    }

    /// True when the database file is locked by another writer — redb allows
    /// only one, so a second Usine (or the CLI) fails to open the store.
    pub fn is_db_locked(&self) -> bool {
        matches!(self, CoreError::Db(e) if matches!(
            **e,
            native_db::db_type::Error::RedbDatabaseError(redb::DatabaseError::DatabaseAlreadyOpen)
        ))
    }

    /// True for a storage-level I/O failure (disk full, read-only filesystem…)
    /// — including redb's sticky `PreviousIo`, which persists until the
    /// database is reopened. redb's errors don't chain to their cause, so each
    /// wrapping variant is matched by hand.
    pub fn is_storage_io(&self) -> bool {
        use native_db::db_type::Error as E;
        match self {
            CoreError::Io(_) | CoreError::DbUnavailable(_) => true,
            CoreError::Db(e) => match &**e {
                E::Redb(redb::Error::Io(_) | redb::Error::PreviousIo) => true,
                E::RedbDatabaseError(redb::DatabaseError::Storage(s))
                | E::RedbTransactionError(redb::TransactionError::Storage(s))
                | E::RedbStorageError(s)
                | E::RedbTableError(redb::TableError::Storage(s))
                | E::RedbCommitError(redb::CommitError::Storage(s))
                | E::RedbCompactionError(redb::CompactionError::Storage(s)) => storage_is_io(s),
                E::Io(_) => true,
                _ => false,
            },
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use native_db::db_type::Error as E;

    fn enospc() -> std::io::Error {
        std::io::Error::from_raw_os_error(28)
    }

    #[test]
    fn storage_io_errors_are_detected_through_every_wrapper() {
        let cases: Vec<CoreError> = vec![
            E::Redb(redb::Error::Io(enospc())).into(),
            E::Redb(redb::Error::PreviousIo).into(),
            E::RedbDatabaseError(redb::DatabaseError::Storage(redb::StorageError::Io(
                enospc(),
            )))
            .into(),
            E::RedbTransactionError(redb::TransactionError::Storage(
                redb::StorageError::PreviousIo,
            ))
            .into(),
            E::RedbStorageError(redb::StorageError::Io(enospc())).into(),
            E::RedbTableError(redb::TableError::Storage(redb::StorageError::PreviousIo)).into(),
            E::RedbCommitError(redb::CommitError::Storage(redb::StorageError::Io(enospc()))).into(),
            E::RedbCompactionError(redb::CompactionError::Storage(
                redb::StorageError::PreviousIo,
            ))
            .into(),
            E::Io(enospc()).into(),
            CoreError::Io(enospc()),
            CoreError::DbUnavailable("x".into()),
        ];
        for c in cases {
            assert!(c.is_storage_io(), "{c:?}");
        }
    }

    #[test]
    fn non_io_errors_are_not_storage_io() {
        let cases: Vec<CoreError> = vec![
            E::KeyNotFound { key: vec![1] }.into(),
            E::RedbStorageError(redb::StorageError::Corrupted("bad".into())).into(),
            E::RedbDatabaseError(redb::DatabaseError::DatabaseAlreadyOpen).into(),
            CoreError::NotFound("card".into()),
        ];
        for c in cases {
            assert!(!c.is_storage_io(), "{c:?}");
        }
    }

    #[test]
    fn db_error_message_names_the_underlying_cause() {
        let e: CoreError = E::RedbTransactionError(redb::TransactionError::Storage(
            redb::StorageError::Io(enospc()),
        ))
        .into();
        let msg = e.to_string();
        assert!(
            msg.starts_with("database error: Redb transaction error"),
            "{msg}"
        );
        assert!(msg.contains("No space left on device"), "{msg}");
    }
}
