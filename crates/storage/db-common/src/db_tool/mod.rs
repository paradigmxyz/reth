//! Common db operations

use boyer_moore_magiclen::BMByte;
use eyre::Result;
use reth_db_api::{
    cursor::{DbCursorRO, DbDupCursorRO},
    database::Database,
    table::{Decode, Decompress, DupSort, Table, TableRow},
    transaction::{DbTx, DbTxMut},
    RawTable, TableViewer, Tables,
};
use reth_fs_util as fs;
use reth_node_types::NodeTypesWithDB;
use reth_provider::{
    providers::ProviderNodeTypes, ChainSpecProvider, DBProvider, ProviderFactory,
    StorageSettingsCache,
};
use reth_trie_db::TrieTableAdapter;
use std::{path::Path, sync::Arc};
use tracing::info;

/// Wrapper over DB that implements many useful DB queries.
#[derive(Debug)]
pub struct DbTool<N: NodeTypesWithDB> {
    /// The provider factory that the db tool will use.
    pub provider_factory: ProviderFactory<N>,
}

impl<N: NodeTypesWithDB> DbTool<N> {
    /// Get an [`Arc`] to the underlying chainspec.
    pub fn chain(&self) -> Arc<N::ChainSpec> {
        self.provider_factory.chain_spec()
    }

    /// Grabs the contents of the table within a certain index range and places the
    /// entries into a [`HashMap`][std::collections::HashMap].
    ///
    /// [`ListFilter`] can be used to further
    /// filter down the desired results. (eg. List only rows which include `0xd3adbeef`)
    pub fn list<T: Table>(&self, filter: &ListFilter) -> Result<(Vec<TableRow<T>>, usize)> {
        self.provider_factory.db_ref().view(|tx| filter.collect_page::<T>(tx, filter.skip, 0))?
    }

    /// Visits an MDBX table, decoding trie tables with the database's storage layout.
    pub fn view_table<R, V: TableViewer<R>>(
        &self,
        table: Tables,
        viewer: &V,
    ) -> Result<R, V::Error> {
        match table {
            Tables::AccountsTrie => reth_trie_db::with_adapter!(self.provider_factory, |A| {
                viewer.view::<<A as TrieTableAdapter>::AccountTrieTable>()
            }),
            Tables::StoragesTrie => reth_trie_db::with_adapter!(self.provider_factory, |A| {
                viewer.view_dupsort::<<A as TrieTableAdapter>::StorageTrieTable>()
            }),
            _ => table.view(viewer),
        }
    }
}

impl<N: ProviderNodeTypes> DbTool<N> {
    /// Takes a DB where the tables have already been created.
    pub fn new(provider_factory: ProviderFactory<N>) -> eyre::Result<Self> {
        // Disable timeout because we are entering a TUI which might read for a long time. We
        // disable on the [`DbTool`] level since it's only used in the CLI.
        provider_factory.provider()?.disable_long_read_transaction_safety();
        Ok(Self { provider_factory })
    }

    /// Grabs the content of the table for the given key
    pub fn get<T: Table>(&self, key: T::Key) -> Result<Option<T::Value>> {
        self.provider_factory.db_ref().view(|tx| tx.get::<T>(key))?.map_err(|e| eyre::eyre!(e))
    }

    /// Returns the first value for `key` whose subkey is greater than or equal to `subkey`,
    /// or `None` if there is no such value.
    pub fn get_dup<T: DupSort>(&self, key: T::Key, subkey: T::SubKey) -> Result<Option<T::Value>> {
        self.provider_factory
            .db_ref()
            .view(|tx| tx.cursor_dup_read::<T>()?.seek_by_key_subkey(key, subkey))?
            .map_err(|e| eyre::eyre!(e))
    }

    /// Drops the database, the static files and ExEx WAL at the given paths.
    pub fn drop<P: AsRef<Path>>(
        &self,
        db_path: P,
        static_files_path: P,
        exex_wal_path: P,
    ) -> Result<()> {
        let db_path = db_path.as_ref();
        info!(target: "reth::cli", "Dropping database at {:?}", db_path);
        fs::remove_dir_all(db_path)?;

        let static_files_path = static_files_path.as_ref();
        info!(target: "reth::cli", "Dropping static files at {:?}", static_files_path);
        fs::remove_dir_all(static_files_path)?;
        fs::create_dir_all(static_files_path)?;

        if exex_wal_path.as_ref().exists() {
            let exex_wal_path = exex_wal_path.as_ref();
            info!(target: "reth::cli", "Dropping ExEx WAL at {:?}", exex_wal_path);
            fs::remove_dir_all(exex_wal_path)?;
        }

        Ok(())
    }

    /// Drops the provided table from the database.
    pub fn drop_table<T: Table>(&self) -> Result<()> {
        self.provider_factory.db_ref().update(|tx| tx.clear::<T>())??;
        Ok(())
    }
}

/// Filters the results coming from the database.
#[derive(Debug)]
pub struct ListFilter {
    /// Skip first N entries.
    pub skip: usize,
    /// Take N entries.
    pub len: usize,
    /// Sequence of bytes that will be searched on values and keys from the database.
    pub search: Vec<u8>,
    /// Minimum row size.
    pub min_row_size: usize,
    /// Minimum key size.
    pub min_key_size: usize,
    /// Minimum value size.
    pub min_value_size: usize,
    /// Reverse order of entries.
    pub reverse: bool,
    /// Only counts the number of filtered entries without decoding and returning them.
    pub only_count: bool,
}

impl ListFilter {
    /// If `search` has a list of bytes, then filter for rows that have this sequence.
    pub const fn has_search(&self) -> bool {
        !self.search.is_empty()
    }

    /// Updates the page with new `skip` and `len` values.
    pub const fn update_page(&mut self, skip: usize, len: usize) {
        self.skip = skip;
        self.len = len;
    }

    /// Reads a page in walk order, counting matches from the start of the snapshot. Rows before
    /// the raw `skip` or the matching-row offset `skip_matches` contribute to the count but are
    /// excluded from the page. A short page gives the exact total when `len` is positive.
    /// Count-only mode scans to the end. A zero `len` returns no rows and a count of zero.
    pub fn list_page<T: Table>(
        &self,
        tx: &impl DbTx,
        skip_matches: usize,
    ) -> Result<(Vec<TableRow<T>>, usize)> {
        self.collect_page::<T>(tx, 0, skip_matches)
    }

    fn collect_page<T: Table>(
        &self,
        tx: &impl DbTx,
        walk_from: usize,
        skip_matches: usize,
    ) -> Result<(Vec<TableRow<T>>, usize)> {
        let mut rows = Vec::new();
        let mut hits = 0;
        if self.len == 0 {
            return Ok((rows, hits))
        }
        let searcher = BMByte::from(&self.search);
        if searcher.is_none() && self.has_search() {
            eyre::bail!("Invalid search.");
        }
        let mut cursor = tx.cursor_read::<RawTable<T>>()?;
        let walker: &mut dyn Iterator<Item = _> =
            if self.reverse { &mut cursor.walk_back(None)? } else { &mut cursor.walk(None)? };
        for (index, row) in walker.enumerate().skip(walk_from) {
            let (key, value) = row?;
            let key = key.into_key();
            let value = value.into_value();
            if key.len() + value.len() < self.min_row_size ||
                key.len() < self.min_key_size ||
                value.len() < self.min_value_size
            {
                continue
            }
            if let Some(searcher) = &searcher &&
                searcher.find_first_in(&value).is_none() &&
                searcher.find_first_in(&key).is_none()
            {
                continue
            }
            hits += 1;
            if index >= self.skip && hits > skip_matches && !self.only_count {
                rows.push((T::Key::decode(&key)?, T::Value::decompress(&value)?));
                if rows.len() == self.len {
                    break
                }
            }
        }
        Ok((rows, hits))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_db_api::tables::CanonicalHeaders;
    use reth_provider::test_utils::create_test_provider_factory;

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn pages_skip_matching_rows_in_walk_order() {
        let tool = DbTool::new(create_test_provider_factory()).unwrap();
        let tx = tool.provider_factory.db_ref().tx_mut().unwrap();
        for number in 1..=12 {
            tx.put::<CanonicalHeaders>(number, [if number % 3 == 0 { 0xff } else { 0 }; 32].into())
                .unwrap();
        }
        tx.commit().unwrap();

        let mut filter = ListFilter {
            skip: 0,
            len: 2,
            search: vec![0xff],
            min_row_size: 0,
            min_key_size: 0,
            min_value_size: 0,
            reverse: false,
            only_count: false,
        };
        let snapshot = tool.provider_factory.db_ref().tx().unwrap();
        let writer = tool.provider_factory.db_ref().tx_mut().unwrap();
        writer.put::<CanonicalHeaders>(13, [0xff; 32].into()).unwrap();
        writer.commit().unwrap();

        for (reverse, start, expected) in [(false, 0, [3, 6, 9, 12]), (true, 1, [12, 9, 6, 3])] {
            filter.reverse = reverse;
            filter.skip = 2;
            let (first, hits) = filter.list_page::<CanonicalHeaders>(&snapshot, 0).unwrap();
            assert_eq!(hits, start + filter.len);
            assert_eq!(
                first.iter().map(|(number, _)| *number).collect::<Vec<_>>(),
                expected[start..hits]
            );
            filter.skip = 0;
            let mut rows = filter.list_page::<CanonicalHeaders>(&snapshot, 0).unwrap().0;
            rows.extend(filter.list_page::<CanonicalHeaders>(&snapshot, 2).unwrap().0);
            assert_eq!(rows.iter().map(|(number, _)| *number).collect::<Vec<_>>(), expected);
            assert!(filter.list_page::<CanonicalHeaders>(&snapshot, 4).unwrap().0.is_empty());
        }

        // In reverse order a fresh snapshot would see block 13 and shift this page by one.
        let unfiltered = ListFilter { search: Vec::new(), reverse: true, ..filter };
        let (rows, _) = unfiltered.list_page::<CanonicalHeaders>(&snapshot, 2).unwrap();
        assert_eq!(rows.iter().map(|(number, _)| *number).collect::<Vec<_>>(), [10, 9]);

        filter.only_count = true;
        filter.skip = 2;
        // The fresh reverse walk skips blocks 13 and 12 before counting matches for --count.
        assert_eq!(tool.list::<CanonicalHeaders>(&filter).unwrap(), (vec![], 3));
        filter.skip = 0;
        assert_eq!(filter.list_page::<CanonicalHeaders>(&snapshot, 0).unwrap(), (vec![], 4));
        filter.len = 0;
        assert_eq!(filter.list_page::<CanonicalHeaders>(&snapshot, 0).unwrap(), (vec![], 0));
    }
}
