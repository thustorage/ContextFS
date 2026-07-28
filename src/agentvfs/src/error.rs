//! Error type for the CAS core. Replaces the C++ ZERO_HASH / false +
//! last_error() sentinels (spec: Error handling). Message TEXT is preserved
//! verbatim where the C++ control plane matches on it — see tree_serialize.

use std::fmt;

#[derive(Debug)]
pub enum CasError {
    Io(std::io::Error),
    /// Present-but-malformed object or serialization.
    Corrupt(String),
    /// Genuinely absent object; message starts "tree object missing: ".
    Missing(String),
    /// Present but unreadable; message starts "tree object unreadable: ".
    Unreadable(String),
    InvalidInput(String),
}

pub type Result<T> = std::result::Result<T, CasError>;

impl fmt::Display for CasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CasError::Io(e) => write!(f, "{e}"),
            CasError::Corrupt(m) | CasError::Missing(m) | CasError::Unreadable(m) | CasError::InvalidInput(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for CasError {}

impl From<std::io::Error> for CasError {
    fn from(e: std::io::Error) -> Self {
        CasError::Io(e)
    }
}
