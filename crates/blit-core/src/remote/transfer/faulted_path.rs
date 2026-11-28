//! otp-7b-2 (D-2026-07-09-1 Q2 rider): a typed error-chain marker
//! naming the file a transfer failure concerns. Per-file read/write
//! errors attach it with `eyre`'s `wrap_err`, and the session driver's
//! `fault_from_report` lifts it into `SessionFault.relative_path` —
//! structured file identity end to end, never scraped from a message.

use std::fmt;

/// The relative path of the file a wrapped transfer error concerns.
#[derive(Debug, Clone)]
pub struct FaultedPath(pub String);

impl fmt::Display for FaultedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "while transferring '{}'", self.0)
    }
}

impl std::error::Error for FaultedPath {}

/// TREE_FIDELITY slice 4, mend 4: a directory a write must make at the
/// destination — its own root, or one on the way to its file — could not be
/// made: which one, with the system's reason beneath it as its source (the
/// chain's I/O kind, for every classifier that reads one). The session
/// driver's `fault_from_report` says a fault whose chain holds it as what
/// happened (`DESTINATION_NOT_MADE`), never as an internal error — told by
/// its type, never by its words.
#[derive(Debug)]
pub struct DestinationNotMade {
    pub directory: std::path::PathBuf,
    pub error: std::io::Error,
}

impl DestinationNotMade {
    pub fn new(directory: &std::path::Path, error: std::io::Error) -> Self {
        Self {
            directory: directory.to_path_buf(),
            error,
        }
    }
}

impl fmt::Display for DestinationNotMade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the destination's directory {} cannot be made",
            self.directory.display()
        )
    }
}

impl std::error::Error for DestinationNotMade {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}
