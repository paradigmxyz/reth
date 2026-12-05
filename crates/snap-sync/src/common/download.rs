//! Client, database and request settings shared by the account, storage and bytecode downloads.
//!
//! Each download holds a [`DownloadContext`] to number its requests and commit verified responses
//! in one transaction, using the blocking pool outside simulation.

use crate::SnapSyncError;
use alloy_primitives::B256;
use reth_concurrency::sync::IS_SIMULATED;
use reth_storage_api::{DBProvider, DatabaseProviderFactory};
use reth_tasks::Runtime;
use std::fmt;

/// Default soft response limit for snap requests, matching common peer limits.
pub const DEFAULT_RESPONSE_BYTES: u64 = 512 * 1024;

/// Inclusive upper bound covering the full trie keyspace.
pub const MAX_HASH: B256 = B256::repeat_byte(0xff);

/// Client, database and request settings a domain download sends and commits through.
pub(crate) struct DownloadContext<C, F> {
    client: C,
    factory: F,
    // Database work stays on the simulation thread; native work uses the blocking pool.
    runtime: Runtime,
    response_bytes: u64,
    // Distinguishes responses to reissued requests.
    request_id: u64,
}

impl<C, F> DownloadContext<C, F> {
    pub(crate) const fn new(client: C, factory: F, runtime: Runtime) -> Self {
        Self { client, factory, runtime, response_bytes: DEFAULT_RESPONSE_BYTES, request_id: 0 }
    }

    pub(crate) const fn client(&self) -> &C {
        &self.client
    }

    pub(crate) const fn factory(&self) -> &F {
        &self.factory
    }

    pub(crate) const fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    pub(crate) const fn response_bytes(&self) -> u64 {
        self.response_bytes
    }

    pub(crate) const fn set_response_bytes(&mut self, response_bytes: u64) {
        self.response_bytes = response_bytes;
    }

    /// Returns the id for the next request.
    pub(crate) const fn next_request_id(&mut self) -> u64 {
        self.request_id = self.request_id.wrapping_add(1);
        self.request_id
    }
}

impl<C, F> DownloadContext<C, F>
where
    F: DatabaseProviderFactory + Clone + 'static,
    F::ProviderRW: DBProvider,
{
    /// Runs `read` inline in simulation, or on the blocking pool for native scans.
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&F::Provider) -> Result<T, SnapSyncError> + Send + 'static,
    ) -> Result<T, SnapSyncError> {
        let factory = self.factory.clone();
        let read = move || read(&factory.database_provider_ro()?);
        if IS_SIMULATED {
            read()
        } else {
            self.runtime.spawn_blocking(read).await.map_err(SnapSyncError::blocking_task)?
        }
    }

    /// Runs `write` in one transaction, committing only if it succeeds.
    ///
    /// Simulation keeps the transaction inline; native execution uses the blocking pool.
    pub(crate) async fn commit<T: Send + 'static>(
        &self,
        write: impl FnOnce(&F::ProviderRW) -> Result<T, SnapSyncError> + Send + 'static,
    ) -> Result<T, SnapSyncError> {
        let factory = self.factory.clone();
        let commit = move || -> Result<T, SnapSyncError> {
            let provider = factory.database_provider_rw()?;
            let output = write(&provider)?;
            provider.commit()?;
            Ok(output)
        };
        if IS_SIMULATED {
            commit()
        } else {
            self.runtime.spawn_blocking(commit).await.map_err(SnapSyncError::blocking_task)?
        }
    }
}

impl<C, F> fmt::Debug for DownloadContext<C, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadContext")
            .field("response_bytes", &self.response_bytes)
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}
