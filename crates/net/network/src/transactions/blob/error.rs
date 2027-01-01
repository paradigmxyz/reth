//! Errors of the eth/72 blob fetcher.

/// Why a body or cells weren't stored in an
/// [`UnverifiedBlobTx`](super::unverified::UnverifiedBlobTx).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum StoreError {
    /// A body is already stored, or the cells overlap stored columns.
    #[error("body or cells already stored")]
    Duplicate,
    /// They can't belong to an eth/72 blob transaction or to the stored body.
    #[error("body or cells don't match an eth/72 blob transaction")]
    Invalid,
    /// The body's commitments or proofs can't belong to its transaction, which no honest peer
    /// sends whatever its validation rules, holding the bytes a valid body needs.
    #[error("body's sidecar doesn't belong to its transaction")]
    Mismatched(usize),
    /// The local transaction type can't carry a sidecar, so it can't be fetched over eth/72.
    #[error("transaction type can't carry a blob sidecar")]
    Unsupported,
    /// The body's input is larger than the pool accepts.
    #[error("body larger than the pool accepts")]
    TooLarge,
    /// The body doesn't fit in the room left for its sender in the fetcher's buffer, holding the
    /// bytes it needs.
    #[error("no room left for the body, which needs {0} bytes")]
    NoRoom(usize),
}
