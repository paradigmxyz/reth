//! Command that exports block history from the database into ERA files.

use crate::common::{AccessRights, CliNodeTypes, Environment, EnvironmentArgs};
use clap::{Args, Parser};
use reth_chainspec::{EthChainSpec, EthereumHardfork, EthereumHardforks, ForkCondition};
use reth_cli::chainspec::ChainSpecParser;
use reth_era::era1::types::execution::MAX_BLOCKS_PER_ERA1;
use reth_era_utils as era;
use reth_provider::{BlockBodyIndicesProvider, BlockNumReader, DatabaseProviderFactory};
use std::{ops::RangeInclusive, path::PathBuf, sync::Arc};
use tracing::info;

#[derive(Debug, Parser)]
pub struct ExportEraCommand<C: ChainSpecParser> {
    #[command(flatten)]
    env: EnvironmentArgs<C>,

    #[clap(flatten)]
    export: ExportArgs,
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// The ERA file format to export: `era1` writes `.era1` files, `ere` writes `.ere` files.
    #[arg(long, value_enum, default_value_t = ExportFileType::Era1, verbatim_doc_comment)]
    file_type: ExportFileType,
    /// The first block to export. Defaults to the genesis block number.
    /// Blocks before Byzantium can only be exported if they have no receipts.
    #[arg(long, value_name = "first-block-number", verbatim_doc_comment)]
    first_block_number: Option<u64>,
    /// The last block to export. Defaults to 8191 blocks after genesis.
    #[arg(long, value_name = "last-block-number", verbatim_doc_comment)]
    last_block_number: Option<u64>,
    /// The maximum number of blocks per file, it can help you to decrease the size of the files.
    /// Must be less than or equal to 8192.
    #[arg(long, value_name = "max-blocks-per-file", verbatim_doc_comment)]
    max_blocks_per_file: Option<u64>,
    /// The directory where the exported ERA files are written.
    /// Defaults to `<data-dir>/<chain>/<format>-export/`, where `<format>` is `era1` or `ere`.
    #[arg(long, value_name = "EXPORT_PATH", verbatim_doc_comment)]
    path: Option<PathBuf>,
}

/// ERA formats accepted by `--file-type`.
///
/// Only `era1`/`ere` are exportable; `era` is listed but rejected at runtime.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum ExportFileType {
    /// Execution blocks written in the `.era1` format.
    Era1,
    /// Execution blocks written in the `.ere` format.
    Ere,
    /// Consensus-layer `.era` format. Not exportable from an execution client; selecting it is an
    /// error.
    Era,
}

impl ExportFileType {
    /// The format name (`era1` / `ere` / `era`), used for log lines and the default directory name.
    const fn format(&self) -> &'static str {
        match self {
            Self::Era1 => "era1",
            Self::Ere => "ere",
            Self::Era => "era",
        }
    }

    /// Rejects consensus-layer `.era`, which can't be produced from the execution database.
    fn ensure_exportable(self) -> eyre::Result<()> {
        if matches!(self, Self::Era) {
            return Err(era_not_exportable());
        }
        Ok(())
    }
}

/// Error returned when a consensus-layer `.era` export is requested. Such files require beacon
/// blocks and state that the execution database does not store.
fn era_not_exportable() -> eyre::Report {
    eyre::eyre!(
        "Consensus-layer ERA (.era) files cannot be exported: they require beacon blocks and \
         state that the execution database does not store. Export `era1` or `ere` instead."
    )
}

impl<C: ChainSpecParser<ChainSpec: EthChainSpec + EthereumHardforks>> ExportEraCommand<C> {
    /// Execute `export-era` command
    pub async fn execute<N>(self, runtime: reth_tasks::Runtime) -> eyre::Result<()>
    where
        N: CliNodeTypes<ChainSpec = C::ChainSpec>,
    {
        let file_type = self.export.file_type;
        file_type.ensure_exportable()?;
        let format = file_type.format();

        let Environment { provider_factory, .. } = self.env.init::<N>(AccessRights::RO, runtime)?;

        // Either the specified path or default to `<data-dir>/<chain>/<format>-export/`.
        let data_dir = match &self.export.path {
            Some(path) => path.clone(),
            None => self
                .env
                .datadir
                .resolve_datadir(self.env.chain.chain())
                .data_dir()
                .join(format!("{format}-export")),
        };

        let genesis_block_number = self.env.chain.genesis().number.unwrap_or_default();
        let export_config = era::ExportConfig {
            network: self.env.chain.chain().to_string(),
            first_block_number: self.export.first_block_number.unwrap_or(genesis_block_number),
            last_block_number: self
                .export
                .last_block_number
                .unwrap_or(genesis_block_number.saturating_add(MAX_BLOCKS_PER_ERA1 as u64 - 1)),
            max_blocks_per_file: self
                .export
                .max_blocks_per_file
                .unwrap_or(MAX_BLOCKS_PER_ERA1 as u64),
            dir: data_dir,
        };

        export_config.validate()?;

        info!(
            target: "reth::cli",
            "Starting {format} block export: blocks {}-{} to {}",
            export_config.first_block_number,
            export_config.last_block_number,
            export_config.dir.display()
        );

        // Only read access is needed for the database provider.
        let provider = provider_factory.database_provider_ro()?;

        ensure_receipts_exportable(
            &provider,
            export_config.first_block_number..=export_config.last_block_number,
            self.env.chain.ethereum_fork_activation(EthereumHardfork::Byzantium),
        )?;

        let exported_files = match file_type {
            ExportFileType::Era1 => era::export::<era::Era1, _>(&provider, &export_config)?,
            ExportFileType::Ere => era::export::<era::Ere, _>(&provider, &export_config)?,
            // Rejected above by `ensure_exportable`.
            ExportFileType::Era => return Err(era_not_exportable()),
        };

        info!(
            target: "reth::cli",
            "Successfully exported {} {format} files to {}",
            exported_files.len(),
            export_config.dir.display()
        );

        Ok(())
    }
}

impl<C: ChainSpecParser> ExportEraCommand<C> {
    /// Returns the underlying chain being used to run this command
    pub fn chain_spec(&self) -> Option<&Arc<C::ChainSpec>> {
        Some(&self.env.chain)
    }
}

/// Check the transaction numbers at the two ends of the pre-Byzantium range before writing files.
/// Equal numbers mean that every block in the range has an empty receipt list.
fn ensure_receipts_exportable(
    provider: &(impl BlockBodyIndicesProvider + BlockNumReader),
    range: RangeInclusive<u64>,
    byzantium: ForkCondition,
) -> eyre::Result<()> {
    let first = *range.start();
    let mut last = *range.end();
    if let Some(activation) = byzantium.block_number() {
        if first >= activation {
            return Ok(())
        }
        last = last.min(activation - 1);
    }
    let last = last.min(provider.last_block_number()?);
    if first > last {
        return Ok(())
    }
    let first_tx = match first.checked_sub(1) {
        Some(previous) => provider.next_tx_num_after_block(previous)?,
        None => 0,
    };
    if first_tx < provider.next_tx_num_after_block(last)? {
        eyre::bail!(
            "cannot export blocks {first}..={last}: the range contains pre-Byzantium receipts, \
             which require post-state roots. The Reth database stores only success flags"
        )
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use reth_db::models::StoredBlockBodyIndices;
    use reth_provider::test_utils::MockEthProvider;

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn checks_only_transactions_in_the_pre_byzantium_part_of_the_range() {
        let provider = MockEthProvider::default().with_genesis_block();
        // Only block 2 has a transaction. Block 3 is the last available block.
        for (number, first_tx_num, tx_count) in [(0, 0, 0), (1, 0, 0), (2, 0, 1), (3, 1, 0)] {
            provider
                .add_block_body_indices(number, StoredBlockBodyIndices { first_tx_num, tx_count });
            let header = Header { number, ..Default::default() };
            provider.add_header(header.hash_slow(), header);
        }
        let byzantium = ForkCondition::Block(3);
        assert_eq!(
            ensure_receipts_exportable(&provider, 0..=3, byzantium).unwrap_err().to_string(),
            "cannot export blocks 0..=2: the range contains pre-Byzantium receipts, \
             which require post-state roots. The Reth database stores only success flags"
        );
        ensure_receipts_exportable(&provider, 0..=1, byzantium).unwrap();
        ensure_receipts_exportable(&provider, 3..=3, byzantium).unwrap();
        ensure_receipts_exportable(&provider, 0..=3, ForkCondition::Block(2)).unwrap();
        ensure_receipts_exportable(&provider, 3..=10, ForkCondition::Never).unwrap();
        ensure_receipts_exportable(&provider, 4..=10, ForkCondition::Never).unwrap();
    }
}
