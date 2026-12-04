//! Command-line execution policy.

use clap::Args;
use eyre::{eyre, Result};
use glob::Pattern;
use std::{collections::BTreeSet, io, path::PathBuf};

/// Fixture selection, comparison policy, and report destinations.
#[derive(Debug, Args)]
pub struct RunConfig {
    /// Execution APIs checkout containing tests/.
    #[arg(long)]
    pub fixture: PathBuf,
    /// Checked-out fixture commit, recorded in reports (does not select a revision).
    #[arg(long, value_parser = parse_revision)]
    pub fixture_revision: Option<String>,
    /// Validate the fixtures and policy without starting a node.
    #[arg(long)]
    pub check: bool,
    /// Include test IDs matching a glob (repeatable; default: all).
    #[arg(long)]
    pub include: Vec<Pattern>,
    /// Exclude test IDs matching a glob (repeatable).
    #[arg(long)]
    pub exclude: Vec<Pattern>,
    /// Exact test IDs expected to fail, one per line, with # comments.
    #[arg(long, default_value = "crates/rpc/rpc-compat-tests/expected-failures.txt")]
    pub expected_failures: PathBuf,
    /// Per-request timeout in seconds.
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout_secs: u64,
    /// Stop after the first unexpected result.
    #[arg(long)]
    pub fail_fast: bool,
    /// Also compare the optional JSON-RPC error data field.
    #[arg(long)]
    pub check_error_data: bool,
    /// JSON report destination.
    #[arg(long, default_value = "target/rpc-compat/report.json")]
    pub report_json: PathBuf,
    /// `JUnit` XML report destination.
    #[arg(long, default_value = "target/rpc-compat/junit.xml")]
    pub report_junit: PathBuf,
}

fn parse_revision(value: &str) -> io::Result<String> {
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fixture revision must be a full hexadecimal commit ID",
        ))
    }
    Ok(value.to_owned())
}

impl RunConfig {
    pub(crate) fn selected(&self, id: &str) -> bool {
        (self.include.is_empty() || self.include.iter().any(|pattern| pattern.matches(id))) &&
            !self.exclude.iter().any(|pattern| pattern.matches(id))
    }
}

pub(crate) fn expected_failures(contents: &str, ids: &BTreeSet<&str>) -> Result<BTreeSet<String>> {
    let mut failures = BTreeSet::new();
    for line in contents.lines() {
        let id = line.split('#').next().unwrap_or_default().trim();
        if id.is_empty() {
            continue
        }
        if !ids.contains(id) {
            return Err(eyre!("unknown expected-failure ID {id:?}; use exact fixture IDs"))
        }
        if !failures.insert(id.to_owned()) {
            return Err(eyre!("duplicate expected-failure ID {id:?}"))
        }
    }
    Ok(failures)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_failures_are_exact_and_checked() {
        let ids = BTreeSet::from(["eth_call/test"]);
        assert_eq!(
            expected_failures("# reason\neth_call/test # detail", &ids).unwrap(),
            BTreeSet::from(["eth_call/test".into()])
        );
        assert_eq!(
            expected_failures("eth_call/*", &ids).unwrap_err().to_string(),
            "unknown expected-failure ID \"eth_call/*\"; use exact fixture IDs"
        );
        assert_eq!(
            expected_failures("eth_call/test\neth_call/test", &ids).unwrap_err().to_string(),
            "duplicate expected-failure ID \"eth_call/test\""
        );
        assert_eq!(parse_revision(&"a".repeat(40)).unwrap(), "a".repeat(40));
        assert_eq!(parse_revision(&"b".repeat(64)).unwrap(), "b".repeat(64));
        for revision in ["main", "", &"g".repeat(40)] {
            assert_eq!(parse_revision(revision).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
    }
}
