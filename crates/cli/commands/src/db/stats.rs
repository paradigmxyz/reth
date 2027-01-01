use crate::{
    common::CliNodeTypes,
    db::{checksum::ChecksumViewer, human_bytes},
};
use clap::Parser;
use eyre::WrapErr;
use itertools::Itertools;
use reth_chainspec::EthereumHardforks;
use reth_db::{
    mdbx,
    static_file::{iter_static_files, StaticFileEntry},
    DatabaseEnv,
};
use reth_db_api::{database::Database, Tables};
use reth_db_common::DbTool;
use reth_fs_util as fs;
use reth_node_builder::{NodePrimitives, NodeTypesWithDB, NodeTypesWithDBAdapter};
use reth_node_core::dirs::{ChainPath, DataDirPath};
use reth_provider::{
    providers::{ProviderNodeTypes, StaticFileProvider},
    RocksDBProviderFactory,
};
use reth_static_file_types::SegmentRangeInclusive;
use std::{fmt, time::Duration};

#[derive(Parser, Debug)]
/// The arguments for the `reth db stats` command
pub struct Command {
    /// Skip consistency checks for static files.
    #[arg(long, default_value_t = false)]
    pub(crate) skip_consistency_checks: bool,

    /// Show only the total size for static files.
    #[arg(long, default_value_t = false)]
    detailed_sizes: bool,

    /// Show detailed information per static file segment.
    #[arg(long, default_value_t = false)]
    detailed_segments: bool,

    /// Show a checksum of each table in the database.
    ///
    /// WARNING: this option will take a long time to run, as it needs to traverse and hash the
    /// entire database.
    ///
    /// For individual table checksums, use the `reth db checksum` command.
    #[arg(long, default_value_t = false)]
    checksum: bool,
}

impl Command {
    /// Execute `db stats` command
    pub fn execute<N: CliNodeTypes<ChainSpec: EthereumHardforks>>(
        self,
        data_dir: ChainPath<DataDirPath>,
        tool: &DbTool<NodeTypesWithDBAdapter<N, DatabaseEnv>>,
    ) -> eyre::Result<()> {
        if self.checksum {
            let checksum_report = self.checksum_report(tool)?;
            println!("{checksum_report}");
            println!("\n");
        }

        let static_files_stats_table = self.static_files_stats_table::<N::Primitives>(data_dir)?;
        println!("{static_files_stats_table}");

        println!("\n");

        let db_stats_table = self.db_stats_table(tool)?;
        println!("{db_stats_table}");

        println!("\n");

        let rocksdb_stats_table = self.rocksdb_stats_table(tool);
        println!("{rocksdb_stats_table}");

        Ok(())
    }

    fn db_stats_table<N: NodeTypesWithDB<DB = DatabaseEnv>>(
        &self,
        tool: &DbTool<N>,
    ) -> eyre::Result<Table> {
        let mut table = Table::new(&[
            "Table Name",
            "# Entries",
            "Branch Pages",
            "Leaf Pages",
            "Overflow Pages",
            "Total Size",
        ]);

        tool.provider_factory.db_ref().view(|tx| {
            let mut db_tables = Tables::ALL.iter().map(|table| table.name()).collect::<Vec<_>>();
            db_tables.sort_unstable();
            let mut total_size = 0;
            for db_table in db_tables {
                let table_db = tx.inner().open_db(Some(db_table)).wrap_err("Could not open db.")?;

                let stats = tx
                    .inner()
                    .db_stat(table_db.dbi())
                    .wrap_err(format!("Could not find table: {db_table}"))?;

                // Defaults to 16KB right now but we should
                // re-evaluate depending on the DB we end up using
                // (e.g. REDB does not have these options as configurable intentionally)
                let page_size = stats.page_size() as usize;
                let leaf_pages = stats.leaf_pages();
                let branch_pages = stats.branch_pages();
                let overflow_pages = stats.overflow_pages();
                let num_pages = leaf_pages + branch_pages + overflow_pages;
                let table_size = page_size * num_pages;

                total_size += table_size;
                table.add_row(vec![
                    db_table.to_string(),
                    stats.entries().to_string(),
                    branch_pages.to_string(),
                    leaf_pages.to_string(),
                    overflow_pages.to_string(),
                    human_bytes(table_size as f64),
                ]);
            }

            table.add_separator();

            table.add_row(vec![
                "Tables".to_string(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                human_bytes(total_size as f64),
            ]);

            let freelist = tx.inner().env().freelist()?;
            let pagesize =
                tx.inner().db_stat(mdbx::Database::freelist_db().dbi())?.page_size() as usize;
            let freelist_size = freelist * pagesize;

            table.add_row(vec![
                "Freelist".to_string(),
                freelist.to_string(),
                String::new(),
                String::new(),
                String::new(),
                human_bytes(freelist_size as f64),
            ]);

            Ok::<(), eyre::Report>(())
        })??;

        Ok(table)
    }

    fn rocksdb_stats_table<N: NodeTypesWithDB>(&self, tool: &DbTool<N>) -> Table {
        let mut table = Table::new(&[
            "RocksDB Table Name",
            "# Entries",
            "SST Size",
            "Memtable Size",
            "Total Size",
            "Pending Compaction",
        ]);

        let stats = tool.provider_factory.rocksdb_provider().table_stats();
        let mut total_sst: u64 = 0;
        let mut total_memtable: u64 = 0;
        let mut total_size: u64 = 0;
        let mut total_pending: u64 = 0;

        for stat in &stats {
            total_sst += stat.sst_size_bytes;
            total_memtable += stat.memtable_size_bytes;
            total_size += stat.estimated_size_bytes;
            total_pending += stat.pending_compaction_bytes;
            table.add_row(vec![
                stat.name.clone(),
                stat.estimated_num_keys.to_string(),
                human_bytes(stat.sst_size_bytes as f64),
                human_bytes(stat.memtable_size_bytes as f64),
                human_bytes(stat.estimated_size_bytes as f64),
                human_bytes(stat.pending_compaction_bytes as f64),
            ]);
        }

        if !stats.is_empty() {
            table.add_separator();

            table.add_row(vec![
                "RocksDB Total".to_string(),
                String::new(),
                human_bytes(total_sst as f64),
                human_bytes(total_memtable as f64),
                human_bytes(total_size as f64),
                human_bytes(total_pending as f64),
            ]);

            let wal_size = tool.provider_factory.rocksdb_provider().wal_size_bytes();
            table.add_row(vec![
                "WAL".to_string(),
                String::new(),
                String::new(),
                String::new(),
                human_bytes(wal_size as f64),
                String::new(),
            ]);
        }

        table
    }

    fn static_files_stats_table<N: NodePrimitives>(
        &self,
        data_dir: ChainPath<DataDirPath>,
    ) -> eyre::Result<Table> {
        let mut table = if self.detailed_sizes {
            Table::new(&[
                "Segment",
                "Block Range",
                "Transaction Range",
                "Shape (columns x rows)",
                "Data Size",
                "Index Size",
                "Offsets Size",
                "Config Size",
                "Total Size",
            ])
        } else {
            Table::new(&[
                "Segment",
                "Block Range",
                "Transaction Range",
                "Shape (columns x rows)",
                "Size",
            ])
        };

        let static_files = iter_static_files(&data_dir.static_files())?;
        let static_file_provider = StaticFileProvider::<N>::read_only(data_dir.static_files())?;

        let mut total_data_size = 0;
        let mut total_index_size = 0;
        let mut total_offsets_size = 0;
        let mut total_config_size = 0;

        for (segment, ranges) in static_files.into_iter().sorted_by_key(|(segment, _)| *segment) {
            let (
                mut segment_columns,
                mut segment_rows,
                mut segment_data_size,
                mut segment_index_size,
                mut segment_offsets_size,
                mut segment_config_size,
            ) = (0, 0, 0, 0, 0, 0);

            for StaticFileEntry { block_range, header, .. } in &ranges {
                let fixed_block_range =
                    static_file_provider.find_fixed_range(segment, block_range.start());
                let jar_provider = static_file_provider
                    .get_segment_provider_for_range(segment, || Some(fixed_block_range), None)?
                    .ok_or_else(|| {
                        eyre::eyre!("Failed to get segment provider for segment: {}", segment)
                    })?;

                let columns = jar_provider.columns();
                let rows = jar_provider.rows();

                let data_size = fs::metadata(jar_provider.data_path())
                    .map(|metadata| metadata.len())
                    .unwrap_or_default();
                let index_size = fs::metadata(jar_provider.index_path())
                    .map(|metadata| metadata.len())
                    .unwrap_or_default();
                let offsets_size = fs::metadata(jar_provider.offsets_path())
                    .map(|metadata| metadata.len())
                    .unwrap_or_default();
                let config_size = fs::metadata(jar_provider.config_path())
                    .map(|metadata| metadata.len())
                    .unwrap_or_default();

                if self.detailed_segments {
                    let mut row = vec![
                        segment.to_string(),
                        format!("{block_range}"),
                        header.tx_range().map_or("N/A".to_string(), |range| format!("{range}")),
                        format!("{columns} x {rows}"),
                    ];
                    if self.detailed_sizes {
                        row.extend([
                            human_bytes(data_size as f64),
                            human_bytes(index_size as f64),
                            human_bytes(offsets_size as f64),
                            human_bytes(config_size as f64),
                        ]);
                    }
                    row.push(human_bytes(
                        (data_size + index_size + offsets_size + config_size) as f64,
                    ));
                    table.add_row(row);
                } else {
                    if segment_columns > 0 {
                        assert_eq!(segment_columns, columns);
                    } else {
                        segment_columns = columns;
                    }
                    segment_rows += rows;
                    segment_data_size += data_size;
                    segment_index_size += index_size;
                    segment_offsets_size += offsets_size;
                    segment_config_size += config_size;
                }

                total_data_size += data_size;
                total_index_size += index_size;
                total_offsets_size += offsets_size;
                total_config_size += config_size;

                // Manually drop provider, otherwise removal from cache will deadlock.
                drop(jar_provider);

                // Removes from cache, since if we have many files, it may hit ulimit limits
                static_file_provider.remove_cached_provider(segment, fixed_block_range.end());
            }

            if !self.detailed_segments {
                let first_ranges = ranges.first().expect("not empty list of ranges");
                let last_ranges = ranges.last().expect("not empty list of ranges");

                let block_range = SegmentRangeInclusive::new(
                    first_ranges.block_range.start(),
                    last_ranges.block_range.end(),
                );

                // Transaction ranges can be empty, so we need to find the first and last which are
                // not.
                let tx_range = {
                    let start = ranges
                        .iter()
                        .find_map(|entry| entry.header.tx_range().map(|range| range.start()))
                        .unwrap_or_default();
                    let end = ranges
                        .iter()
                        .rev()
                        .find_map(|entry| entry.header.tx_range().map(|range| range.end()));
                    end.map(|end| SegmentRangeInclusive::new(start, end))
                };

                let mut row = vec![
                    segment.to_string(),
                    format!("{block_range}"),
                    tx_range.map_or("N/A".to_string(), |tx_range| format!("{tx_range}")),
                    format!("{segment_columns} x {segment_rows}"),
                ];
                if self.detailed_sizes {
                    row.extend([
                        human_bytes(segment_data_size as f64),
                        human_bytes(segment_index_size as f64),
                        human_bytes(segment_offsets_size as f64),
                        human_bytes(segment_config_size as f64),
                    ]);
                }
                row.push(human_bytes(
                    (segment_data_size +
                        segment_index_size +
                        segment_offsets_size +
                        segment_config_size) as f64,
                ));
                table.add_row(row);
            }
        }

        table.add_separator();

        let mut row = vec!["Total".to_string(), String::new(), String::new(), String::new()];
        if self.detailed_sizes {
            row.extend([
                human_bytes(total_data_size as f64),
                human_bytes(total_index_size as f64),
                human_bytes(total_offsets_size as f64),
                human_bytes(total_config_size as f64),
            ]);
        }
        row.push(human_bytes(
            (total_data_size + total_index_size + total_offsets_size + total_config_size) as f64,
        ));
        table.add_row(row);

        Ok(table)
    }

    fn checksum_report<N: ProviderNodeTypes>(&self, tool: &DbTool<N>) -> eyre::Result<Table> {
        let mut table = Table::new(&["Table", "Checksum", "Elapsed"]);

        let db_tables = Tables::ALL;
        let mut total_elapsed = Duration::default();

        for &db_table in db_tables {
            let (checksum, elapsed) =
                tool.view_table(db_table, &ChecksumViewer::new(tool)).unwrap();

            // increment duration for final report
            total_elapsed += elapsed;

            // add rows containing checksums to the table
            table.add_row(vec![
                db_table.to_string(),
                format!("{checksum:x}"),
                format!("{elapsed:?}"),
            ]);
        }

        // add a separator for the final report
        table.add_separator();

        // add the final report
        table.add_row(vec![
            "Total elapsed".to_string(),
            String::new(),
            format!("{total_elapsed:?}"),
        ]);

        Ok(table)
    }
}

/// A table that prints as a Markdown table, with each column as wide as its widest cell.
#[derive(Debug)]
struct Table {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn new(header: &[&str]) -> Self {
        Self { header: header.iter().map(|column| column.to_string()).collect(), rows: Vec::new() }
    }

    /// Adds a row, which must have one cell per column.
    fn add_row(&mut self, row: Vec<String>) {
        self.rows.push(row);
    }

    /// Adds a row of dashes that are as wide as the columns are so far.
    fn add_separator(&mut self) {
        let separator = self.column_widths().into_iter().map(|width| "-".repeat(width)).collect();
        self.rows.push(separator);
    }

    /// Returns the width of the widest cell of each column, the header included.
    fn column_widths(&self) -> Vec<usize> {
        let mut widths = self.header.iter().map(|cell| cell.chars().count()).collect::<Vec<_>>();
        for row in &self.rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.chars().count());
            }
        }
        widths
    }
}

impl fmt::Display for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let widths = self.column_widths();
        let write_row = |f: &mut fmt::Formatter<'_>, row: &[String]| -> fmt::Result {
            f.write_str("|")?;
            for (cell, &width) in row.iter().zip(&widths) {
                write!(f, " {cell:<width$} |")?;
            }
            Ok(())
        };

        write_row(f, &self.header)?;
        f.write_str("\n|")?;
        for width in &widths {
            write!(f, "{:-<width$}|", "", width = width + 2)?;
        }
        for row in &self.rows {
            f.write_str("\n")?;
            write_row(f, row)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_prints_as_markdown() {
        let mut table = Table::new(&["Name", "Size"]);
        table.add_row(vec!["Headers".to_string(), "1.5 KiB".to_string()]);
        table.add_separator();
        table.add_row(vec!["Total elapsed".to_string(), String::new()]);

        assert_eq!(
            table.to_string(),
            [
                "| Name          | Size    |",
                "|---------------|---------|",
                "| Headers       | 1.5 KiB |",
                "| -------       | ------- |",
                "| Total elapsed |         |",
            ]
            .join("\n")
        );
    }
}
