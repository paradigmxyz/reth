//! JSON and `JUnit` reports share one result model.

use eyre::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Report {
    pub(crate) fixture_revision: String,
    pub(crate) duration_ms: u128,
    pub(crate) results: Vec<TestResult>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TestResult {
    pub(crate) id: String,
    pub(crate) outcome: Outcome,
    pub(crate) duration_ms: u128,
    pub(crate) detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Outcome {
    Pass,
    Fail,
    Xfail,
    Xpass,
}

impl Outcome {
    pub(crate) const fn unexpected(self) -> bool {
        matches!(self, Self::Fail | Self::Xpass)
    }
}

impl Report {
    pub(crate) fn write(&self, json: &Path, junit: &Path) -> Result<()> {
        write(json, &serde_json::to_string_pretty(self)?)?;
        let mut xml = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"rpc-compat\" tests=\"{}\" failures=\"{}\" skipped=\"{}\">\n", self.results.len(), self.results.iter().filter(|result| result.outcome.unexpected()).count(), self.results.iter().filter(|result| result.outcome == Outcome::Xfail).count());
        for result in &self.results {
            xml.push_str(&format!(
                "<testcase name=\"{}\" time=\"{}.{:03}\">",
                escape(&result.id),
                result.duration_ms / 1000,
                result.duration_ms % 1000
            ));
            if result.outcome.unexpected() {
                xml.push_str(&format!(
                    "<failure message=\"{:?}\">{}</failure>",
                    result.outcome,
                    escape(result.detail.as_deref().unwrap_or("unexpected pass"))
                ));
            } else if result.outcome == Outcome::Xfail {
                xml.push_str(&format!(
                    "<skipped message=\"expected failure\"/><system-out>{}</system-out>",
                    escape(result.detail.as_deref().unwrap_or_default())
                ));
            }
            xml.push_str("</testcase>\n");
        }
        xml.push_str("</testsuite>\n");
        write(junit, &xml)
    }
}

fn write(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        reth_fs_util::create_dir_all(parent)?;
    }
    reth_fs_util::write(path, contents)?;
    Ok(())
}

fn escape(value: &str) -> String {
    value
        .chars()
        .filter(|ch| matches!(ch, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup_and_removes_invalid_xml_characters() {
        assert_eq!(
            escape("<&>\"'\0\u{1b}\u{fffe}\u{ffff}\t\n\rλ😀"),
            "&lt;&amp;&gt;&quot;&apos;\t\n\rλ😀"
        );
    }
}
