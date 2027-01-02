use clap::Parser;
use itertools::{EitherOrBoth, Itertools};
use reth_db::{open_db_read_only, tables_to_generic, DatabaseEnv};
use reth_db_api::{
    cursor::DbCursorRO,
    database::Database,
    table::{Encode, IntoVec, Table},
    transaction::DbTx,
    Tables,
};
use reth_db_common::DbTool;
use reth_node_builder::{NodeTypes, NodeTypesWithDBAdapter};
use reth_node_core::{
    args::DatabaseArgs,
    dirs::{DataDirPath, PlatformPath},
};
use std::{
    collections::BTreeMap,
    fmt::Debug,
    fs::{self, File},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
};
use tracing::{info, warn};

#[derive(Parser, Debug)]
/// The arguments for the `reth db diff` command
pub struct Command {
    /// The path to the data dir for all reth files and subdirectories.
    #[arg(long, verbatim_doc_comment)]
    secondary_datadir: PlatformPath<DataDirPath>,

    /// Arguments for the second database
    #[command(flatten)]
    second_db: DatabaseArgs,

    /// The table name to diff. If not specified, all tables are diffed.
    #[arg(long, verbatim_doc_comment)]
    table: Option<Tables>,

    /// The output directory for the diff report.
    #[arg(long, verbatim_doc_comment)]
    output: PlatformPath<PathBuf>,
}

impl Command {
    /// Execute the `db diff` command.
    ///
    /// This first opens the `db/` folder from the secondary datadir, where the second database is
    /// opened read-only.
    ///
    /// The tool will then iterate through all key-value pairs for the primary and secondary
    /// databases. The value for each key will be compared with its corresponding value in the
    /// other database. If the values are different, a discrepancy will be recorded in-memory. If
    /// one key is present in one database but not the other, this will be recorded as an "extra
    /// element" for that database.
    ///
    /// The discrepancies and extra elements, along with a brief summary of the diff results are
    /// then written to a file in the output directory.
    pub fn execute<T: NodeTypes>(
        self,
        tool: &DbTool<NodeTypesWithDBAdapter<T, DatabaseEnv>>,
    ) -> eyre::Result<()> {
        warn!("Make sure the node is not running when running `reth db diff`!");
        // open second db
        let second_db_path: PathBuf = self.secondary_datadir.join("db").into();
        let second_db = open_db_read_only(&second_db_path, self.second_db.database_args())?;

        let tables = match &self.table {
            Some(table) => std::slice::from_ref(table),
            None => Tables::ALL,
        };

        for table in tables {
            let mut primary_tx = tool.provider_factory.db_ref().tx()?;
            let mut secondary_tx = second_db.tx()?;

            // disable long read transaction safety, since this will run for a while and it's
            // expected that the node is not running
            primary_tx.disable_long_read_transaction_safety();
            secondary_tx.disable_long_read_transaction_safety();

            let table_name = table.name();

            info!("Analyzing table {table_name}...");
            let result = tables_to_generic!(table, |Table| find_diffs_advanced::<Table>(
                &primary_tx,
                &secondary_tx
            ))?;
            info!("Done analyzing table {table_name}!");

            write_report(table_name, &result, self.output.as_ref())?;
        }

        Ok(())
    }
}

/// Writes the diff report for a table, if there are any differences.
fn write_report(table: &str, result: &TableDiffResult, output_dir: &Path) -> eyre::Result<()> {
    // Pretty info summary header: newline then header
    info!("");
    info!("Diff results for {table}:");

    // analyze the result and print some stats
    let discrepancies = result.discrepancies.len();
    let extra_elements = result.extra_elements.len();

    if discrepancies == 0 && extra_elements == 0 {
        info!("No discrepancies or extra elements found in table {table}");
        return Ok(());
    }

    // create directory and open file
    fs::create_dir_all(output_dir)?;
    let file_name = format!("{table}.txt");
    let mut file = BufWriter::new(File::create(output_dir.join(&file_name))?);

    // Make a pretty summary header for the table
    writeln!(file, "Diff results for {table}")?;

    if discrepancies > 0 {
        // write to file
        writeln!(file, "Found {discrepancies} discrepancies in table {table}")?;

        // also print to info
        info!("Found {discrepancies} discrepancies in table {table}");
    } else {
        // write to file
        writeln!(file, "No discrepancies found in table {table}")?;

        // also print to info
        info!("No discrepancies found in table {table}");
    }

    if extra_elements > 0 {
        // write to file
        writeln!(file, "Found {extra_elements} extra elements in table {table}")?;

        // also print to info
        info!("Found {extra_elements} extra elements in table {table}");
    } else {
        writeln!(file, "No extra elements found in table {table}")?;

        // also print to info
        info!("No extra elements found in table {table}");
    }

    info!("Writing diff results for {table} to {file_name}...");

    if discrepancies > 0 {
        writeln!(file, "Discrepancies:")?;
    }

    for discrepancy in result.discrepancies.values() {
        writeln!(file, "{discrepancy}")?;
    }

    if extra_elements > 0 {
        writeln!(file, "Extra elements:")?;
    }

    for extra_element in result.extra_elements.values() {
        writeln!(file, "{extra_element}")?;
    }

    file.flush()?;
    let full_file_name = output_dir.join(file_name);
    info!("Done writing diff results for {table} to {}", full_file_name.display());
    Ok(())
}

/// This diff algorithm is slightly different, it will walk _each_ table, cross-checking for the
/// element in the other table.
fn find_diffs_advanced<T: Table>(
    primary_tx: &impl DbTx,
    secondary_tx: &impl DbTx,
) -> eyre::Result<TableDiffResult>
where
    T::Value: PartialEq,
{
    // initialize the zipped walker
    let mut primary_zip_cursor =
        primary_tx.cursor_read::<T>().expect("Was not able to obtain a cursor.");
    let primary_walker = primary_zip_cursor.walk(None)?;

    let mut secondary_zip_cursor =
        secondary_tx.cursor_read::<T>().expect("Was not able to obtain a cursor.");
    let secondary_walker = secondary_zip_cursor.walk(None)?;
    let zipped_cursor = primary_walker.zip_longest(secondary_walker);

    // initialize the cursors for seeking when we are cross checking elements
    let mut primary_cursor =
        primary_tx.cursor_read::<T>().expect("Was not able to obtain a cursor.");

    let mut secondary_cursor =
        secondary_tx.cursor_read::<T>().expect("Was not able to obtain a cursor.");

    let mut result = TableDiffResult::default();

    // Continue checking both walkers after one is exhausted. An entry in the remaining walker
    // can still match an earlier key from the other table.
    for entries in zipped_cursor {
        let ((primary_key, primary_value), (secondary_key, secondary_value)) = match entries {
            EitherOrBoth::Both(primary, secondary) => (primary?, secondary?),
            EitherOrBoth::Left(primary) => {
                let (key, value) = primary?;
                let other = secondary_cursor.seek_exact(key.clone())?.map(|(_, value)| value);
                result.try_push_discrepancy::<T>(key, Some(value), other);
                continue
            }
            EitherOrBoth::Right(secondary) => {
                let (key, value) = secondary?;
                let other = primary_cursor.seek_exact(key.clone())?.map(|(_, value)| value);
                result.try_push_discrepancy::<T>(key, other, Some(value));
                continue
            }
        };

        if primary_key != secondary_key {
            // if the keys are different, we need to check if the key is in the other table
            let crossed_secondary =
                secondary_cursor.seek_exact(primary_key.clone())?.map(|(_, value)| value);
            result.try_push_discrepancy::<T>(
                primary_key.clone(),
                Some(primary_value),
                crossed_secondary,
            );

            // now do the same for the primary table
            let crossed_primary =
                primary_cursor.seek_exact(secondary_key.clone())?.map(|(_, value)| value);
            result.try_push_discrepancy::<T>(
                secondary_key.clone(),
                crossed_primary,
                Some(secondary_value),
            );
        } else {
            // the keys are the same, so we need to compare the values
            result.try_push_discrepancy::<T>(
                primary_key,
                Some(primary_value),
                Some(secondary_value),
            );
        }
    }

    Ok(result)
}

/// Includes a table element between two databases with the same key, but different values
#[derive(Debug)]
struct TableDiffElement<T: Table> {
    /// The key for the element
    #[expect(dead_code)]
    key: T::Key,

    /// The element from the first table
    #[expect(dead_code)]
    first: T::Value,

    /// The element from the second table
    #[expect(dead_code)]
    second: T::Value,
}

/// The diff result for an entire table, with elements already formatted for the report.
///
/// Both maps are keyed by the encoded table key, which sorts in database order.
#[derive(Default)]
struct TableDiffResult {
    /// All elements of the database that are different
    discrepancies: BTreeMap<Vec<u8>, String>,

    /// Any extra elements, and the table they are in
    extra_elements: BTreeMap<Vec<u8>, String>,
}

impl TableDiffResult {
    /// Try to push a diff result into the discrepancy set, only pushing if the given elements are
    /// different, and the discrepancy does not exist anywhere already.
    fn try_push_discrepancy<T>(
        &mut self,
        key: T::Key,
        first: Option<T::Value>,
        second: Option<T::Value>,
    ) where
        T: Table,
        T::Value: PartialEq,
    {
        // nothing to record if both elements are equal or missing
        if first == second {
            return
        }

        let encoded_key = key.clone().encode().into_vec();

        // do not bother recording if the key is already in the discrepancies or extra elements
        // maps
        if self.discrepancies.contains_key(&encoded_key) ||
            self.extra_elements.contains_key(&encoded_key)
        {
            return
        }

        match (first, second) {
            (Some(first), Some(second)) => {
                self.discrepancies.insert(
                    encoded_key,
                    format!("{:#?}", TableDiffElement::<T> { key, first, second }),
                );
            }
            (Some(first), None) => {
                self.extra_elements.insert(
                    encoded_key,
                    format!("{:#?}", ExtraTableElement::<T>::First { key, value: first }),
                );
            }
            (None, Some(second)) => {
                self.extra_elements.insert(
                    encoded_key,
                    format!("{:#?}", ExtraTableElement::<T>::Second { key, value: second }),
                );
            }
            (None, None) => {}
        }
    }
}

/// A single extra element from a table
#[derive(Debug)]
enum ExtraTableElement<T: Table> {
    /// The extra element that is in the first table
    #[expect(dead_code)]
    First { key: T::Key, value: T::Value },

    /// The extra element that is in the second table
    #[expect(dead_code)]
    Second { key: T::Key, value: T::Value },
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use reth_db::{tables::CanonicalHeaders, test_utils::create_test_rw_db};
    use reth_db_api::transaction::DbTxMut;

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn diff_reports_extra_rows_at_the_end_of_either_table() {
        let short = create_test_rw_db();
        let long = create_test_rw_db();
        short.update(|tx| tx.put::<CanonicalHeaders>(0, B256::ZERO)).unwrap().unwrap();
        long.update(|tx| {
            for number in 0..=2 {
                tx.put::<CanonicalHeaders>(number, B256::ZERO)?;
            }
            Ok::<_, reth_db::DatabaseError>(())
        })
        .unwrap()
        .unwrap();

        let short = short.tx().unwrap();
        let long = long.tx().unwrap();
        for (primary, secondary) in [(&short, &long), (&long, &short)] {
            let result = find_diffs_advanced::<CanonicalHeaders>(primary, secondary).unwrap();
            assert!(result.discrepancies.is_empty());
            assert_eq!(
                result.extra_elements.keys().collect::<Vec<_>>(),
                [&1u64.encode().into_vec(), &2u64.encode().into_vec()]
            );
        }
    }
}
