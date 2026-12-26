use super::tui::{DbListTUI, Page};
use alloy_primitives::hex;
use clap::{builder::RangedU64ValueParser, Parser};
use eyre::WrapErr;
use reth_chainspec::EthereumHardforks;
use reth_db::{transaction::DbTx, DatabaseEnv};
use reth_db_api::{database::Database, table::Table, RawTable, TableViewer, Tables};
use reth_db_common::{DbTool, ListFilter};
use reth_node_builder::{NodeTypes, NodeTypesWithDBAdapter};
use tracing::error;

#[derive(Parser, Debug)]
/// The arguments for the `reth db list` command
pub struct Command {
    /// The table name
    table: Tables,
    /// Skip first N entries
    #[arg(long, short, default_value_t = 0)]
    skip: usize,
    /// Reverse the order of the entries. If enabled last table entries are read.
    #[arg(long, short, default_value_t = false)]
    reverse: bool,
    /// How many items to take from the walker
    #[arg(long, short, default_value_t = 5, value_parser = RangedU64ValueParser::<usize>::new().range(1..))]
    len: usize,
    /// Search parameter for both keys and values. Prefix it with `0x` to search for binary data,
    /// and text otherwise.
    ///
    /// ATTENTION! For compressed tables (`Transactions` and `Receipts`), there might be
    /// missing results since the search uses the raw uncompressed value from the database.
    #[arg(long)]
    search: Option<String>,
    /// Minimum size of row in bytes
    #[arg(long, default_value_t = 0)]
    min_row_size: usize,
    /// Minimum size of key in bytes
    #[arg(long, default_value_t = 0)]
    min_key_size: usize,
    /// Minimum size of value in bytes
    #[arg(long, default_value_t = 0)]
    min_value_size: usize,
    /// Returns the number of rows found.
    #[arg(long, short)]
    count: bool,
    /// Dump as JSON instead of using TUI.
    #[arg(long, short)]
    json: bool,
    /// Output bytes instead of human-readable decoded value
    #[arg(long)]
    raw: bool,
}

impl Command {
    /// Execute `db list` command
    pub fn execute<N: NodeTypes<ChainSpec: EthereumHardforks>>(
        self,
        tool: &DbTool<NodeTypesWithDBAdapter<N, DatabaseEnv>>,
    ) -> eyre::Result<()> {
        tool.view_table(self.table, &ListTableViewer { tool, args: &self })
    }

    /// Generate [`ListFilter`] from command.
    pub fn list_filter(&self) -> eyre::Result<ListFilter> {
        let search = match self.search.as_deref() {
            Some(search) => {
                if let Some(search) = search.strip_prefix("0x") {
                    hex::decode(search).wrap_err(
                        "Invalid hex content after 0x prefix in --search (expected valid hex like 0xdeadbeef).",
                    )?
                } else {
                    search.as_bytes().to_vec()
                }
            }
            None => Vec::new(),
        };

        Ok(ListFilter {
            skip: self.skip,
            len: self.len,
            search,
            min_row_size: self.min_row_size,
            min_key_size: self.min_key_size,
            min_value_size: self.min_value_size,
            reverse: self.reverse,
            only_count: self.count,
        })
    }
}

struct ListTableViewer<'a, N: NodeTypes> {
    tool: &'a DbTool<NodeTypesWithDBAdapter<N, DatabaseEnv>>,
    args: &'a Command,
}

type ReadTx = <DatabaseEnv as Database>::TX;

impl<N: NodeTypes> ListTableViewer<'_, N> {
    /// Lists the viewed table, using `json` to dump a filtered list of rows as pretty JSON along
    /// with the number of rows found. All TUI pages use matching-row offsets in one snapshot.
    fn list(
        &self,
        json: &dyn Fn(&ListFilter) -> eyre::Result<(String, usize)>,
        page: &dyn Fn(&ListFilter, &ReadTx, usize) -> eyre::Result<Page>,
    ) -> eyre::Result<()> {
        self.tool.provider_factory.db_ref().view(|tx| {
            // We may be using the tui for a long time
            tx.disable_long_read_transaction_safety();

            let table_db = tx.inner().open_db(Some(self.args.table.name())).wrap_err("Could not open db.")?;
                    let stats = tx.inner().db_stat(table_db.dbi()).wrap_err(format!("Could not find table: {}", self.args.table.name()))?;
            let total_entries = stats.entries();
            let final_entry_idx = total_entries.saturating_sub(1);
            let non_interactive = self.args.json || self.args.count;
            if !non_interactive && self.args.skip > final_entry_idx {
                error!(
                    target: "reth::cli",
                    "Start index {start} is greater than the final entry index ({final_entry_idx}) in the table {table}",
                    start = self.args.skip,
                    final_entry_idx = final_entry_idx,
                    table = self.args.table.name()
                );
                return Ok(())
            }


            let mut list_filter = self.args.list_filter()?;

            if non_interactive {
                let (list, count) = json(&list_filter)?;

                if self.args.count {
                    println!("{count} entries found.")
                } else {
                    println!("{list}");
                }
                Ok(())
            } else {
                let filtered = list_filter.has_search() || list_filter.min_row_size > 0 ||
                    list_filter.min_key_size > 0 || list_filter.min_value_size > 0;
                let first = if total_entries == 0 {
                    Page::default()
                } else {
                    page(&list_filter, tx, 0)?
                };
                DbListTUI::new(Box::new(|skip, len| {
                    list_filter.update_page(0, len);
                    page(&list_filter, tx, skip)
                }), first, self.args.len, (!filtered).then_some(total_entries)).run()
            }
        })??;

        Ok(())
    }
}

impl<N: NodeTypes> TableViewer<()> for ListTableViewer<'_, N> {
    type Error = eyre::Report;

    fn view<T: Table>(&self) -> Result<(), Self::Error> {
        if self.args.raw {
            return self.list(
                &|filter| {
                    let (rows, count) = self.tool.list::<RawTable<T>>(filter)?;
                    let rows = rows
                        .into_iter()
                        .map(|(key, value)| Ok((key.key()?, value.into_value())))
                        .collect::<eyre::Result<Vec<_>>>()?;
                    Ok((serde_json::to_string_pretty(&rows)?, count))
                },
                &|filter, tx, skip_matches| {
                    let (rows, matched) = filter.list_page::<RawTable<T>>(tx, skip_matches)?;
                    let entries = rows
                        .into_iter()
                        .map(|(key, value)| {
                            Ok((
                                format!("{:?}", key.key()?),
                                serde_json::to_string(value.raw_value())?,
                            ))
                        })
                        .collect::<eyre::Result<_>>()?;
                    Ok(Page { entries, matched })
                },
            )
        }
        self.list(
            &|filter| {
                let (rows, count) = self.tool.list::<T>(filter)?;
                Ok((serde_json::to_string_pretty(&rows)?, count))
            },
            &|filter, tx, skip_matches| {
                let (rows, matched) = filter.list_page::<T>(tx, skip_matches)?;
                let entries = rows
                    .into_iter()
                    .map(|(key, value)| {
                        let value = serde_json::to_string_pretty(&value);
                        (
                            format!("{key:?}"),
                            value.unwrap_or_else(|error| {
                                format!("Error serializing value: {error}")
                            }),
                        )
                    })
                    .collect();
                Ok(Page { entries, matched })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_rejects_zero_len() {
        let result = Command::try_parse_from(["list", "Headers", "--len", "0"]);

        assert!(result.is_err());
    }

    #[test]
    fn command_accepts_positive_len() {
        let command = Command::try_parse_from(["list", "Headers", "--len", "10"]).unwrap();

        assert_eq!(command.len, 10);
    }
}
