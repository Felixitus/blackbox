use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("CSV error: {0}")]
    Csv(#[from] csv::Error),
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("collector `{collector}` failed: {message}")]
    Collector { collector: &'static str, message: String },
    #[error("frame capture: {0}")]
    Capture(String),
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// The database file is damaged (as opposed to busy or missing).
    pub fn is_damaged_database(&self) -> bool {
        matches!(self, Error::Db(rusqlite::Error::SqliteFailure(f, _))
            if matches!(f.code, rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_databases_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.db");
        std::fs::write(&path, vec![b'x'; 4096]).unwrap();
        let e: Error = rusqlite::Connection::open(&path)
            .and_then(|c| c.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)))
            .unwrap_err()
            .into();
        assert!(e.is_damaged_database(), "{e}");
        assert!(!Error::Other("x".into()).is_damaged_database());
    }
}
