//! eth/72 blob transactions, whose bodies arrive without blobs and whose cells are fetched
//! separately.

mod custody;
mod error;
mod fetcher;
mod role;
mod unverified;

pub(crate) use custody::fetch_custody_gains;
pub(crate) use fetcher::BlobFetcher;
