//! Execution APIs conversation parsing.

use crate::matcher::validate_envelope;
use eyre::{eyre, Context, Result};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};
use walkdir::WalkDir;

#[derive(Debug)]
pub(crate) struct RpcTestCase {
    pub(crate) id: String,
    pub(crate) spec_only: bool,
    pub(crate) exchanges: Vec<RpcExchange>,
    pub(crate) script: String,
}

#[derive(Debug)]
pub(crate) struct RpcExchange {
    pub(crate) request_raw: String,
    pub(crate) request: Value,
    pub(crate) expected: Value,
}

impl RpcTestCase {
    fn parse(id: String, contents: &str) -> Result<Self> {
        let mut test = Self { id, spec_only: false, exchanges: Vec::new(), script: String::new() };
        let mut pending = None;
        let mut lines = contents.lines().enumerate();
        while let Some((index, line)) = lines.next() {
            let line = line.trim();
            if line.is_empty() {
                continue
            }
            if line == "--" {
                test.script = lines.map(|(_, line)| line).collect::<Vec<_>>().join("\n");
                break
            }
            if let Some(comment) = line.strip_prefix("//") {
                if pending.is_none() && test.exchanges.is_empty() {
                    test.spec_only |= comment.trim().starts_with("speconly:");
                }
            } else if let Some(raw) = line.strip_prefix(">>") {
                if pending.is_some() {
                    return Err(eyre!("{}:{}: request before previous response", test.id, index + 1))
                }
                let request = serde_json::from_str::<Value>(raw)?;
                if request.get("method").and_then(Value::as_str).is_none() {
                    return Err(eyre!("{}:{}: request has no string method", test.id, index + 1))
                }
                pending = Some((raw.trim().to_owned(), request));
            } else if let Some(raw) = line.strip_prefix("<<") {
                let (request_raw, request) = pending
                    .take()
                    .ok_or_else(|| eyre!("{}:{}: response before request", test.id, index + 1))?;
                let expected = serde_json::from_str(raw)?;
                validate_envelope(&expected, &request).wrap_err_with(|| {
                    format!("{}:{}: invalid expected response", test.id, index + 1)
                })?;
                test.exchanges.push(RpcExchange { request_raw, request, expected });
            } else {
                return Err(eyre!("{}:{}: invalid fixture line {line:?}", test.id, index + 1))
            }
        }
        if pending.is_some() {
            return Err(eyre!("{}: request has no response", test.id))
        }
        if test.exchanges.is_empty() {
            return Err(eyre!("{}: fixture contains no exchanges", test.id))
        }
        Ok(test)
    }
}

pub(crate) fn discover(root: &Path) -> Result<Vec<RpcTestCase>> {
    let mut paths = Vec::new();
    for entry in WalkDir::new(root).follow_links(false).follow_root_links(false) {
        let entry = entry?;
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|ext| ext == "io") {
            paths.push(entry.into_path());
        }
    }
    paths.sort();
    let mut ids = BTreeSet::new();
    paths
        .into_iter()
        .map(|path| {
            let relative = path.strip_prefix(root)?.with_extension("");
            let id = relative
                .iter()
                .map(|part| {
                    let part = part
                        .to_str()
                        .ok_or_else(|| eyre!("fixture ID is not UTF-8: {}", path.display()))?;
                    if part.trim() != part ||
                        part.contains(['\\', '#', '\u{fffe}', '\u{ffff}']) ||
                        part.chars().any(char::is_control)
                    {
                        return Err(eyre!("invalid fixture ID component {part:?}"))
                    }
                    Ok(part)
                })
                .collect::<Result<Vec<_>>>()?
                .join("/");
            if !ids.insert(id.clone()) {
                return Err(eyre!("duplicate fixture ID {id:?}"))
            }
            RpcTestCase::parse(id, &reth_fs_util::read_to_string(&path)?)
                .wrap_err_with(|| format!("invalid fixture {}", path.display()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_conversations_and_preserves_script() {
        let conversation = ">> {\"id\":1,\"method\":\"eth_syncing\"}\n<< {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":false}\n// speconly: not a header\n>> {\"id\":2,\"method\":\"eth_chainId\"}\n<< {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":\"0x1\"}\n--\nthrow new Error('failed');";
        assert!(!RpcTestCase::parse("test".into(), conversation).unwrap().spec_only);
        let test =
            RpcTestCase::parse("test".into(), &format!("// speconly: example\n{conversation}"))
                .unwrap();
        assert!(test.spec_only);
        assert_eq!(test.exchanges.len(), 2);
        assert_eq!(test.script, "throw new Error('failed');");
    }

    #[test]
    fn rejects_incomplete_exchange() {
        let error = RpcTestCase::parse("test".into(), ">> {\"method\":\"eth_syncing\"}\n--\ntrue")
            .unwrap_err();
        assert_eq!(error.to_string(), "test: request has no response");
        for response in [
            r#"{"id":1,"result":false}"#,
            r#"{"jsonrpc":"2.0","id":2,"result":false}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":false,"error":{"code":-1,"message":"bad"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1}}"#,
        ] {
            let error = RpcTestCase::parse(
                "test".into(),
                &format!(">> {{\"id\":1,\"method\":\"eth_syncing\"}}\n<< {response}"),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), "test:2: invalid expected response");
        }
    }
}
